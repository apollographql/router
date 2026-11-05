use std::collections::HashMap;
use std::pin::Pin;
use std::string::FromUtf8Error;
use std::time::Duration;
use std::time::Instant;

use docker_credential::CredentialRetrievalError;
use docker_credential::DockerCredential;
use futures::Stream;
use futures::StreamExt;
use futures::stream;
use oci_client::Client;
use oci_client::Reference;
use oci_client::client::ClientConfig;
use oci_client::client::ClientProtocol;
use oci_client::errors::OciDistributionError;
use oci_client::errors::OciErrorCode;
use oci_client::secrets::RegistryAuth;
use thiserror::Error;
use tokio::sync::mpsc::channel;
use tokio_stream::wrappers::ReceiverStream;
use tracing::instrument::WithSubscriber;
use url::Url;

use crate::uplink::license_enforcement::Error as LicenseError;
use crate::uplink::license_enforcement::License;
use crate::uplink::schema::SchemaState;

/// Type of OCI reference
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OciReferenceType {
    /// Tag reference (e.g., `:latest`, `:v1.0.0`)
    Tag,
    /// SHA256 digest reference (e.g., `@sha256:...`)
    Digest,
}

/// Validate an OCI reference string and determine its type.
///
/// Uses the OCI distribution spec reference parser to validate the reference,
/// then determines if it's a tag or digest reference.
pub(crate) fn validate_oci_reference(
    reference: &str,
) -> Result<(String, OciReferenceType), anyhow::Error> {
    // Quick check if the reference contains a domain name since the parser will accept
    // no domain and default to docker.io which is not appropriate.
    if reference.starts_with([':', '@']) {
        return Err(anyhow::anyhow!(
            "invalid graph artifact reference '{}': must specify registry before reference",
            reference
        ));
    }

    // Parse the reference using OCI distribution spec parser
    reference
        .parse::<Reference>()
        .map_err(|e| {
            anyhow::anyhow!(
                "invalid graph artifact reference '{}': {}",
                reference,
                e
            )
        })
        .and_then(|parsed_reference| {
            // Determine reference type using pattern matching
            match (parsed_reference.digest(), parsed_reference.tag()) {
                (Some(digest), None) => {
                    tracing::debug!("validated OCI digest reference: {}", digest);
                    Ok((reference.to_string(), OciReferenceType::Digest))
                }
                (None, Some(tag)) => {
                    tracing::debug!("validated OCI tag reference: {}", tag);
                    Ok((reference.to_string(), OciReferenceType::Tag))
                }
                (Some(_), Some(_)) => {
                    // This shouldn't happen with proper OCI references, but handle it gracefully
                    Err(anyhow::anyhow!(
                        "invalid graph artifact reference '{}': reference cannot have both digest and tag",
                        reference
                    ))
                }
                (None, None) => {
                    Err(anyhow::anyhow!(
                        "invalid graph artifact reference '{}': must specify either a digest (@algorithm:digest) or tag (:tag)",
                        reference
                    ))
                }
            }
        })
}

/// How the router authenticates to an OCI registry.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RegistryAuthMode {
    /// Send the graph API key to an Apollo-hosted registry; use the Docker credential store for
    /// any other host.
    #[default]
    Auto,
    /// Always send the graph API key, for a proxy or mirror that forwards to Apollo's registry
    /// under another hostname.
    ApolloKey,
    /// Always use the Docker credential store (`~/.docker/config.json` and credential helpers).
    DockerCredentials,
    /// Send no credentials.
    Anonymous,
}

/// Configuration for fetching one OCI artifact: a resolved slot of the `registry` section, or
/// the CLI's `--graph-artifact-reference`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OciConfig {
    /// The Apollo key: `<YOUR_GRAPH_API_KEY>`.
    /// Only required (and present) when `reference` points at an Apollo-hosted registry.
    pub apollo_key: Option<String>,

    /// OCI Compliant URL pointing to the release bundle
    pub reference: String,

    /// Hot reload enabled
    pub hot_reload: bool,

    /// The duration between polling
    pub poll_interval: Duration,

    /// Whether to use SSL (HTTPS) when connecting to the OCI registry.
    /// Determined once at config creation from the registry hostname and
    /// the `APOLLO_GRAPH_ARTIFACT_UNSECURE_HOSTS` environment variable.
    pub use_ssl: bool,

    /// How to authenticate to the registry.
    pub auth: RegistryAuthMode,
}

#[derive(Debug, Clone)]
pub(crate) struct OciContent {
    pub schema: String,
    pub launch_id: Option<String>,
}

#[derive(Debug, Error)]
pub(crate) enum OciError {
    #[error("oci distribution error: {0}")]
    Distribution(OciDistributionError),
    #[error("oci parsing error: {0}")]
    Parse(oci_client::ParseError),
    #[error("expected oci layer with media type '{0}' not found in manifest")]
    LayerNotFound(String),
    #[error("unable to parse layer: {0}")]
    LayerParse(FromUtf8Error),
    #[error("unable to parse license: {0}")]
    LicenseParse(LicenseError),
    #[error("unable to decompress persisted query chunk layer: {0}")]
    ChunkDecompress(std::io::Error),
}

const APOLLO_REGISTRY_ENDING: &str = "apollographql.com";
const APOLLO_REGISTRY_USERNAME: &str = "apollo-registry";
const APOLLO_SCHEMA_MEDIA_TYPE: &str = "application/apollo.schema";
//  Keep in sync with value in mdg-private/monorepo/libs/entitlements/oci/model/src/main/kotlin/apollo/entitlements/oci/model/EntitlementArtifact.kt:15
const ENTITLEMENT_MEDIA_TYPE: &str = "application/vnd.apollographql.entitlement.v1+jwt";
const APOLLO_MANIFEST_ENTITLEMENT_ID_ANNOTATION: &str = "com.apollograph.graph.entitlement.id";
const APOLLO_MANIFEST_LAUNCH_ID_ANNOTATION: &str = "com.apollograph.launch.id";
/// Media type of persisted query chunk layers on a graph artifact image. Each blob is the
/// gzipped JSON of one persisted query manifest chunk (the same document the router reads
/// from GCS when Uplink serves chunk URLs); the layer digest is the SHA-256 of the gzipped
/// bytes.
const APOLLO_PERSISTED_QUERY_CHUNK_MEDIA_TYPE: &str =
    "application/vnd.apollo.persisted-query-chunk.v1+gzip";

impl From<oci_client::ParseError> for OciError {
    fn from(value: oci_client::ParseError) -> Self {
        OciError::Parse(value)
    }
}

impl From<OciDistributionError> for OciError {
    fn from(value: OciDistributionError) -> Self {
        OciError::Distribution(value)
    }
}

impl From<FromUtf8Error> for OciError {
    fn from(value: FromUtf8Error) -> Self {
        OciError::LayerParse(value)
    }
}

impl From<LicenseError> for OciError {
    fn from(value: LicenseError) -> Self {
        OciError::LicenseParse(value)
    }
}

impl OciError {
    /// A 404-shaped registry error. For entitlements this is expected during rollout (the account is
    /// not backfilled yet, or the key lacks access; the proxy deliberately serves both as 404), so it
    /// is a quiet retry, never a revocation signal: revocation always arrives as a newer JWT.
    pub(crate) fn is_transient_not_found(&self) -> bool {
        match self {
            OciError::Distribution(OciDistributionError::ImageManifestNotFoundError(_)) => true,
            OciError::Distribution(OciDistributionError::ServerError { code, .. }) => *code == 404,
            OciError::Distribution(OciDistributionError::RegistryError { envelope, .. }) => {
                envelope.errors.iter().any(|error| {
                    matches!(
                        error.code,
                        OciErrorCode::ManifestUnknown
                            | OciErrorCode::NotFound
                            | OciErrorCode::NameUnknown
                    )
                })
            }
            _ => false,
        }
    }

    /// A manifest that exists but carries no entitlement JWT layer is malformed, not
    /// "not yet present": it won't fix itself on the next poll, so the router boots
    /// unlicensed instead of retrying.
    pub(crate) fn is_missing_entitlement_layer(&self) -> bool {
        matches!(self, OciError::LayerNotFound(media_type) if media_type == ENTITLEMENT_MEDIA_TYPE)
    }
}

/// Determine whether a resolved registry hostname belongs to Apollo's own registry.
fn is_apollo_registry(server: &str) -> bool {
    server
        .strip_suffix('/')
        .unwrap_or(server)
        .ends_with(APOLLO_REGISTRY_ENDING)
}

/// Determine whether an (unparsed) OCI graph artifact reference points at an
/// Apollo-hosted registry. Used to decide whether `APOLLO_KEY` is required.
pub(crate) fn is_apollo_graph_artifact_reference(reference: &str) -> bool {
    reference
        .parse::<Reference>()
        .is_ok_and(|r| is_apollo_registry(r.resolve_registry()))
}

fn build_auth(
    reference: &Reference,
    apollo_key: Option<&str>,
    mode: RegistryAuthMode,
) -> RegistryAuth {
    let server = reference
        .resolve_registry()
        .strip_suffix('/')
        .unwrap_or_else(|| reference.resolve_registry());

    match mode {
        RegistryAuthMode::Anonymous => return RegistryAuth::Anonymous,
        RegistryAuthMode::ApolloKey => {
            if let Some(apollo_key) = apollo_key {
                tracing::debug!("using registry authentication");
                return RegistryAuth::Basic(
                    APOLLO_REGISTRY_USERNAME.to_string(),
                    apollo_key.to_string(),
                );
            }
            tracing::warn!(
                "registry auth is apollo_key but no APOLLO_KEY is set; sending no credentials"
            );
            return RegistryAuth::Anonymous;
        }
        RegistryAuthMode::DockerCredentials => {}
        RegistryAuthMode::Auto => {
            // Check if the server registry ends with apollographql.com
            if is_apollo_registry(server)
                && let Some(apollo_key) = apollo_key
            {
                tracing::debug!("using registry authentication");
                return RegistryAuth::Basic(
                    APOLLO_REGISTRY_USERNAME.to_string(),
                    apollo_key.to_string(),
                );
            }
        }
    }

    match docker_credential::get_credential(server) {
        Err(CredentialRetrievalError::ConfigNotFound)
        | Err(CredentialRetrievalError::NoCredentialConfigured) => RegistryAuth::Anonymous,
        Err(e) => {
            tracing::warn!("error handling docker configuration file: {e}");
            RegistryAuth::Anonymous
        }
        Ok(DockerCredential::UsernamePassword(username, password)) => {
            tracing::debug!("found username/password docker credentials");
            RegistryAuth::Basic(username, password)
        }
        Ok(DockerCredential::IdentityToken(token)) => {
            tracing::debug!("found identity token docker credentials");
            RegistryAuth::Bearer(token)
        }
    }
}

/// Fetch the manifest, extract the blob location, and fetch the schema blob.
async fn fetch_schema_from_reference(
    client: &mut Client,
    auth: &RegistryAuth,
    reference: &Reference,
    oci_config: Option<&OciConfig>,
) -> Result<OciContent, OciError> {
    tracing::debug!("pulling oci manifest");
    // The OCI Client has a pull() function, but that validates that all the layers are in the list of
    // supported layers. Apollo wants to add new layers as features evolve and routers in the field will
    // break if they get an unsupported layer type. Instead, this code narrowly fetches only the layers
    // understands.
    let (manifest, _) = fetch_oci_manifest(client, auth, reference, oci_config, "graph").await?;

    let schema_layer = manifest
        .layers
        .iter()
        .find(|layer| layer.media_type == APOLLO_SCHEMA_MEDIA_TYPE)
        .ok_or_else(|| OciError::LayerNotFound(APOLLO_SCHEMA_MEDIA_TYPE.to_string()))?
        .clone();

    tracing::debug!("pulling oci blob");
    let schema = fetch_oci_blob(client, reference, &schema_layer, "graph").await?;

    let annotations = manifest.annotations;

    let launch_id = match &annotations {
        Some(a) => a.get(APOLLO_MANIFEST_LAUNCH_ID_ANNOTATION),
        None => None,
    }
    .cloned();

    Ok(OciContent {
        schema: String::from_utf8(schema)?,
        launch_id,
    })
}

/// Fetch the full OCI manifest to determine the location of the schema blob
async fn fetch_oci_manifest(
    client: &mut Client,
    auth: &RegistryAuth,
    reference: &Reference,
    oci_config: Option<&OciConfig>,
    artifact: &'static str,
) -> Result<(oci_client::manifest::OciImageManifest, String), OciError> {
    let before_request = Instant::now();
    let registry = reference.registry().to_string();

    let result = client.pull_image_manifest(reference, auth).await;
    let status = if result.is_ok() { "success" } else { "failure" };
    let duration = before_request.elapsed().as_secs_f64();

    u64_counter_with_unit!(
        "apollo.router.oci.manifest",
        "Number of requests to get graph artifact manifest",
        "{request}",
        1u64,
        registry = registry.clone(),
        kind = "get_manifest",
        artifact = artifact,
        status = status
    );
    f64_histogram_with_unit!(
        "apollo.router.oci.manifest.duration",
        "Duration of request to get graph artifact manifest",
        "s",
        duration,
        registry = registry,
        kind = "get_manifest",
        artifact = artifact,
        status = status
    );

    match result {
        Ok(result) => Ok(result),
        Err(err) => {
            // Log error with consistent message format when oci_config is provided
            if oci_config.is_some() {
                tracing::error!("error fetching manifest digest from oci registry: {}", err);
            }
            Err(err.into())
        }
    }
}

/// Fetch the schema from the OCI blob
async fn fetch_oci_blob(
    client: &mut Client,
    reference: &Reference,
    schema_layer: &oci_client::manifest::OciDescriptor,
    artifact: &'static str,
) -> Result<Vec<u8>, OciError> {
    let before_request = Instant::now();
    let registry = reference.registry().to_string();

    let mut blob_data = Vec::new();
    let result = client
        .pull_blob(reference, schema_layer, &mut blob_data)
        .await;

    let status = if result.is_ok() { "success" } else { "failure" };
    let duration = before_request.elapsed().as_secs_f64();

    u64_counter_with_unit!(
        "apollo.router.oci.blob",
        "Number of requests to get graph artifact blob",
        "{request}",
        1u64,
        registry = registry.clone(),
        kind = "get_blob",
        artifact = artifact,
        status = status
    );
    f64_histogram_with_unit!(
        "apollo.router.oci.blob.duration",
        "Duration of request to get graph artifact blob",
        "s",
        duration,
        registry = registry,
        kind = "get_blob",
        artifact = artifact,
        status = status
    );

    result?;
    Ok(blob_data)
}

const UNSECURE_HOSTS_ENV_VAR: &str = "APOLLO_GRAPH_ARTIFACT_UNSECURE_HOSTS";
const DEFAULT_UNSECURE_HOSTS: &[&str] = &["localhost", "127.0.0.1", "dockerhost"];

/// Parse a comma-separated string of unsecure hosts. Empty entries are ignored.
fn parse_unsecure_hosts(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn unsecure_hosts() -> Vec<String> {
    match std::env::var(UNSECURE_HOSTS_ENV_VAR) {
        Ok(val) => parse_unsecure_hosts(&val),
        Err(_) => DEFAULT_UNSECURE_HOSTS
            .iter()
            .map(|s| s.to_string())
            .collect(),
    }
}

/// Extract the hostname from a registry string like "host", "host:port",
/// "http://host:port", or an IPv6 address like "[::1]:port".
/// If a scheme is already present, it is parsed directly; otherwise a dummy
/// scheme is prepended so `url::Url` can parse it.
/// IPv6 addresses are returned without brackets (e.g. "::1" not "[::1]").
fn extract_host(registry: &str) -> Option<String> {
    let url = if registry.contains("://") {
        Url::parse(registry).ok()?
    } else {
        Url::parse(&format!("dummy://{registry}")).ok()?
    };
    url.host().map(|h| match h {
        url::Host::Ipv6(addr) => addr.to_string(),
        other => other.to_string(),
    })
}

/// Check whether `registry` matches any entry in `hosts`, comparing only the
/// hostname portion (stripping any port).
fn is_unsecure_host(registry: &str, hosts: &[String]) -> bool {
    extract_host(registry).is_some_and(|host| hosts.iter().any(|h| h == &host))
}

/// Determine whether SSL should be used for the given OCI reference.
///
/// Consults the `APOLLO_GRAPH_ARTIFACT_UNSECURE_HOSTS` environment variable,
/// which contains a comma-separated list of hostnames that should use HTTP
/// instead of HTTPS. When the variable is unset, the defaults are "localhost",
/// "127.0.0.1", and "dockerhost". Setting it to an empty string disables all
/// HTTP overrides.
pub(crate) fn should_use_ssl(reference: &str) -> bool {
    reference
        .parse::<Reference>()
        .map_or(true, |r| !is_unsecure_host(r.registry(), &unsecure_hosts()))
}

impl OciConfig {
    fn client_protocol(&self) -> ClientProtocol {
        if self.use_ssl {
            ClientProtocol::Https
        } else {
            ClientProtocol::Http
        }
    }
}

/// Fetch the manifest digest (without fetching the full manifest) to detect changes
/// Authenticated with the graph API key from the config
pub(crate) async fn fetch_oci_manifest_digest(oci_config: &OciConfig) -> Result<String, OciError> {
    let reference: Reference = oci_config.reference.as_str().parse()?;
    let auth = build_auth(
        &reference,
        oci_config.apollo_key.as_deref(),
        oci_config.auth,
    );
    let protocol = oci_config.client_protocol();

    let client = Client::new(ClientConfig {
        protocol,
        ..Default::default()
    });

    fetch_manifest_digest_from_reference(&auth, &client, &reference, "graph").await
}

/// Fetch the manifest digest for an arbitrary reference in the same registry
async fn fetch_manifest_digest_from_reference(
    auth: &RegistryAuth,
    client: &Client,
    reference: &Reference,
    artifact: &'static str,
) -> Result<String, OciError> {
    let before_request = Instant::now();
    let registry = reference.registry().to_string();
    let result = client.fetch_manifest_digest(reference, auth).await;
    let status = if result.is_ok() { "success" } else { "failure" };
    let duration = before_request.elapsed().as_secs_f64();

    u64_counter_with_unit!(
        "apollo.router.oci.manifest",
        "Number of requests to get graph artifact manifest",
        "{request}",
        1u64,
        registry = registry.clone(),
        kind = "head_manifest",
        artifact = artifact,
        status = status
    );
    f64_histogram_with_unit!(
        "apollo.router.oci.manifest.duration",
        "Duration of request to get graph artifact manifest",
        "s",
        duration,
        registry = registry,
        kind = "head_manifest",
        artifact = artifact,
        status = status
    );

    match result {
        Ok(digest) => Ok(digest),
        Err(err) => {
            tracing::error!("error fetching manifest digest from oci registry: {}", err);
            Err(err.into())
        }
    }
}

/// Fetch a schema OCI bundle by parsing the graph artifact reference, building auth,
/// inferring the correct protocol, and calling the internal fetch function.
pub(crate) async fn fetch_schema_oci(oci_config: &OciConfig) -> Result<OciContent, OciError> {
    let reference: Reference = oci_config.reference.as_str().parse()?;
    let auth = build_auth(
        &reference,
        oci_config.apollo_key.as_deref(),
        oci_config.auth,
    );
    let protocol = oci_config.client_protocol();

    tracing::debug!(
        "prepared to fetch schema from oci over {:?}, auth anonymous? {:?}",
        protocol,
        auth == RegistryAuth::Anonymous
    );

    match fetch_schema_from_reference(
        &mut Client::new(ClientConfig {
            protocol,
            ..Default::default()
        }),
        &auth,
        &reference,
        Some(oci_config),
    )
    .await
    {
        Ok(content) => Ok(content),
        Err(err) => {
            tracing::error!("error fetching schema from oci registry: {}", err);
            Err(err)
        }
    }
}

/// Type alias for OCI schema stream
type OciSchemaStream = Pin<Box<dyn Stream<Item = Result<SchemaState, OciError>> + Send>>;

/// Create a schema stream from OCI config based on reference type and hot-reload setting.
///
/// Returns a stream that yields schema updates based on the configuration:
/// - Tag + hot-reload: Streams updates as the tag changes
/// - Tag + no hot-reload: Returns an error (not yet allowed)
/// - Digest + hot-reload: Returns an error (digests never change)
/// - Digest + no hot-reload: Fetches schema once and returns it as a single-item stream
pub(crate) fn create_oci_schema_stream(
    oci_config: OciConfig,
) -> Result<OciSchemaStream, anyhow::Error> {
    // Validate the reference to determine its type
    let (_, ref_type) = validate_oci_reference(&oci_config.reference)?;

    match (ref_type, oci_config.hot_reload) {
        (OciReferenceType::Tag, true) => Ok(Box::pin(stream_schema_from_oci(oci_config))),
        (OciReferenceType::Tag, false) => Err(anyhow::anyhow!(
            "Tag references without --hot-reload are not yet supported."
        )),
        (OciReferenceType::Digest, true) => Err(anyhow::anyhow!(
            "Digest references are immutable so --hot-reload flag is not allowed."
        )),
        (OciReferenceType::Digest, false) => {
            let oci_config_clone = oci_config.clone();
            let stream = stream::once(async move {
                fetch_schema_oci(&oci_config_clone)
                    .await
                    .map(|oci_content| SchemaState {
                        sdl: oci_content.schema,
                        launch_id: None,
                    })
            });
            Ok(Box::pin(stream))
        }
    }
}

/// Regularly fetch the schema from OCI registry at the configured polling interval
pub(crate) fn stream_schema_from_oci(
    oci_config: OciConfig,
) -> impl Stream<Item = Result<SchemaState, OciError>> {
    let (sender, receiver) = channel(2);

    let task = async move {
        let mut last_digest: Option<String> = None;
        let mut polling_time = oci_config.poll_interval;
        loop {
            match fetch_oci_manifest_digest(&oci_config).await {
                Ok(current_digest) => {
                    if last_digest.as_deref() == Some(current_digest.as_str()) {
                        // Digest unchanged, skip fetching the full schema
                        tracing::debug!("oci manifest digest unchanged, skipping schema fetch");
                    } else {
                        // Digest changed, fetch the full schema
                        tracing::debug!("oci manifest digest changed, fetching schema");

                        match fetch_schema_oci(&oci_config).await {
                            Ok(oci_result) => {
                                tracing::debug!("fetched schema from oci registry");
                                let schema_state = SchemaState {
                                    sdl: oci_result.schema,
                                    launch_id: oci_result.launch_id,
                                };
                                if let Err(e) = sender.send(Ok(schema_state)).await {
                                    tracing::debug!(
                                        "failed to push to stream. This is likely to be because the router is shutting down: {e}"
                                    );
                                    break;
                                } else {
                                    // Only update the digest if the schema fetch was successful
                                    last_digest = Some(current_digest);
                                }
                            }
                            Err(err) => {
                                if let Some(retry_after) = parse_rate_limit_error(&err) {
                                    polling_time = retry_after.max(Duration::from_secs(10)); // Minimum 10 second backoff
                                }

                                // Error logging is now handled in fetch_schema_oci
                                if let Err(e) = sender.send(Err(err)).await {
                                    tracing::debug!(
                                        "failed to send error to oci stream. This is likely to be because the router is shutting down: {e}"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    // It should not be possible to get a rate limit error here since the client will automatically move to a get request if the digest is not found, but just in case
                    if let Some(retry_after) = parse_rate_limit_error(&err) {
                        polling_time = retry_after.max(Duration::from_secs(10)); // Minimum 10 second backoff
                    }

                    if let Err(e) = sender.send(Err(err)).await {
                        tracing::debug!(
                            "failed to send error to oci stream. This is likely to be because the router is shutting down: {e}"
                        );
                        break;
                    }
                }
            }

            tokio::time::sleep(polling_time).await;
            polling_time = oci_config.poll_interval;
        }
    };
    drop(tokio::task::spawn(task.with_current_subscriber()));

    ReceiverStream::new(receiver).boxed()
}

/// The persisted query chunks of one graph artifact image: the decompressed JSON documents of
/// each persisted-query chunk layer, in manifest layer order (the order the persisted query
/// manifest is assembled in).
pub(crate) type OciPersistedQueryChunks = Vec<String>;

/// Type alias for the OCI persisted query chunk stream
pub(crate) type OciPersistedQueryChunkStream =
    Pin<Box<dyn Stream<Item = Result<OciPersistedQueryChunks, OciError>> + Send>>;

/// Create a persisted query chunk stream from the persisted-queries artifact's OCI config.
/// The reference type alone decides the behavior: a tag is the variant's pointer and is polled
/// for moves, a digest is immutable and is fetched exactly once. Unlike the schema stream, the
/// `--hot-reload` flag plays no part (it governs local file watching, and like Uplink-sourced
/// persisted queries, a pointer tag is always followed). The artifact is standalone: it lives in
/// its own repository and is fetched and polled independently of the schema image, so a
/// persisted query publish and a schema publish never wait on each other.
pub(crate) fn create_oci_pq_chunk_stream(
    oci_config: OciConfig,
) -> Result<OciPersistedQueryChunkStream, anyhow::Error> {
    let (_, ref_type) = validate_oci_reference(&oci_config.reference)?;

    match ref_type {
        OciReferenceType::Tag => Ok(Box::pin(stream_pq_chunks_from_oci(oci_config))),
        OciReferenceType::Digest => {
            let stream = stream::once(async move {
                fetch_pq_chunks(&oci_config, &mut HashMap::new())
                    .await
                    .map(|fetched| fetched.chunks)
            });
            Ok(Box::pin(stream))
        }
    }
}

/// The persisted-queries artifact's chunk documents, in manifest layer order, with their layer
/// digests (for change detection across polls).
struct FetchedPqChunks {
    chunks: OciPersistedQueryChunks,
    chunk_digests: Vec<String>,
}

/// Regularly poll the persisted-queries artifact for chunk changes at the configured interval.
/// HEADs the manifest digest each tick and only GETs the manifest when it moved; chunk blobs
/// are cached by digest across polls, so a persisted query publish fetches only new or changed
/// chunks.
///
/// A zero-layer artifact is an emptied list and emits an empty manifest (which, in enforcing
/// mode, blocks all traffic); an absent tag means no list is linked to this variant and
/// surfaces as a fetch error rather than an empty manifest, so the two stay distinguishable.
pub(crate) fn stream_pq_chunks_from_oci(
    oci_config: OciConfig,
) -> impl Stream<Item = Result<OciPersistedQueryChunks, OciError>> {
    let (sender, receiver) = channel(2);

    let task = async move {
        let mut last_digest: Option<String> = None;
        let mut last_chunk_digests: Option<Vec<String>> = None;
        let mut chunk_cache: HashMap<String, String> = HashMap::new();
        let mut polling_time = oci_config.poll_interval;
        loop {
            match fetch_oci_manifest_digest(&oci_config).await {
                Ok(current_digest) => {
                    if last_digest.as_deref() == Some(current_digest.as_str()) {
                        tracing::debug!(
                            "oci manifest digest unchanged, skipping persisted query chunk fetch"
                        );
                    } else {
                        match fetch_pq_chunks(&oci_config, &mut chunk_cache).await {
                            Ok(FetchedPqChunks {
                                chunks,
                                chunk_digests,
                            }) => {
                                if last_chunk_digests.as_ref() == Some(&chunk_digests) {
                                    // The manifest moved but carries the same persisted query
                                    // layers (an annotation-only change); remember the digest so
                                    // the manifest isn't refetched every tick, but don't swap the
                                    // manifest downstream.
                                    tracing::debug!(
                                        "oci persisted query chunk layers unchanged, skipping update"
                                    );
                                    last_digest = Some(current_digest);
                                } else if let Err(e) = sender.send(Ok(chunks)).await {
                                    tracing::debug!(
                                        "failed to push to stream. This is likely to be because the router is shutting down: {e}"
                                    );
                                    break;
                                } else {
                                    // Only advance on a successful send so a failed fetch retries
                                    last_digest = Some(current_digest);
                                    last_chunk_digests = Some(chunk_digests);
                                }
                            }
                            Err(err) => {
                                if let Some(retry_after) = parse_rate_limit_error(&err) {
                                    polling_time = retry_after.max(Duration::from_secs(10)); // Minimum 10 second backoff
                                }

                                if let Err(e) = sender.send(Err(err)).await {
                                    tracing::debug!(
                                        "failed to send error to oci stream. This is likely to be because the router is shutting down: {e}"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    if let Some(retry_after) = parse_rate_limit_error(&err) {
                        polling_time = retry_after.max(Duration::from_secs(10)); // Minimum 10 second backoff
                    }

                    if let Err(e) = sender.send(Err(err)).await {
                        tracing::debug!(
                            "failed to send error to oci stream. This is likely to be because the router is shutting down: {e}"
                        );
                        break;
                    }
                }
            }

            tokio::time::sleep(polling_time).await;
            polling_time = oci_config.poll_interval;
        }
    };
    drop(tokio::task::spawn(task.with_current_subscriber()));

    ReceiverStream::new(receiver).boxed()
}

/// Fetch the persisted-queries artifact's manifest and materialize its chunk layers, reusing
/// `chunk_cache` (digest -> decompressed JSON) for layers already fetched on a previous poll.
/// Returns the chunks in manifest layer order together with their layer digests. The cache is
/// replaced with exactly the surviving layers, so chunks dropped from the artifact are evicted.
async fn fetch_pq_chunks(
    oci_config: &OciConfig,
    chunk_cache: &mut HashMap<String, String>,
) -> Result<FetchedPqChunks, OciError> {
    let reference: Reference = oci_config.reference.as_str().parse()?;
    let auth = build_auth(
        &reference,
        oci_config.apollo_key.as_deref(),
        oci_config.auth,
    );
    let mut client = Client::new(ClientConfig {
        protocol: oci_config.client_protocol(),
        ..Default::default()
    });

    let (manifest, _) = fetch_oci_manifest(
        &mut client,
        &auth,
        &reference,
        Some(oci_config),
        "persisted queries",
    )
    .await?;

    let chunk_layers: Vec<_> = manifest
        .layers
        .iter()
        .filter(|layer| layer.media_type == APOLLO_PERSISTED_QUERY_CHUNK_MEDIA_TYPE)
        .cloned()
        .collect();

    let mut chunks = Vec::with_capacity(chunk_layers.len());
    let mut chunk_digests = Vec::with_capacity(chunk_layers.len());
    let mut new_cache = HashMap::new();
    for layer in &chunk_layers {
        let chunk = match chunk_cache.get(&layer.digest) {
            Some(cached) => cached.clone(),
            None => {
                let compressed =
                    fetch_oci_blob(&mut client, &reference, layer, "persisted queries").await?;
                decompress_pq_chunk(&compressed)?
            }
        };
        new_cache.insert(layer.digest.clone(), chunk.clone());
        chunk_digests.push(layer.digest.clone());
        chunks.push(chunk);
    }
    *chunk_cache = new_cache;

    Ok(FetchedPqChunks {
        chunks,
        chunk_digests,
    })
}

/// Decompress a gzipped persisted query chunk blob into its JSON document.
fn decompress_pq_chunk(compressed: &[u8]) -> Result<String, OciError> {
    let mut decoder = flate2::read::GzDecoder::new(compressed);
    let mut json = String::new();
    std::io::Read::read_to_string(&mut decoder, &mut json).map_err(OciError::ChunkDecompress)?;
    Ok(json)
}

fn parse_rate_limit_error(error: &OciError) -> Option<Duration> {
    if let OciError::Distribution(OciDistributionError::RegistryError { envelope, .. }) = error
        && let Some(error) = envelope
            .errors
            .iter()
            .find(|error| error.code == OciErrorCode::Toomanyrequests)
    {
        return error
            .detail
            .get("retryAfter")
            .and_then(|value| value.as_u64())
            .map(Duration::from_secs);
    }
    None
}

/// Read the entitlement identifier off the graph artifact manifest annotations. `Ok(None)` means
/// the manifest predates the annotation.
async fn fetch_entitlement_id(
    client: &mut Client,
    auth: &RegistryAuth,
    graph_reference: &Reference,
) -> Result<Option<String>, OciError> {
    let (graph_manifest, _) =
        fetch_oci_manifest(client, auth, graph_reference, None, "graph").await?;
    // Return entitlement id if &annotations is Some(_) and contains the id
    // Otherwise, return None
    Ok(graph_manifest
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(APOLLO_MANIFEST_ENTITLEMENT_ID_ANNOTATION))
        .cloned())
}

type OciLicenseStream = Pin<Box<dyn Stream<Item = Result<Option<License>, OciError>> + Send>>;

/// The license, discovered from the graph artifact `oci_config` names: its manifest's
/// entitlement identifier annotation points at `entitlements/<id>:latest` in the same registry
/// and under the same path prefix as the graph repository.
pub(crate) fn create_oci_license_stream(
    oci_config: OciConfig,
) -> Result<OciLicenseStream, anyhow::Error> {
    // Validate the reference to determine its type
    validate_oci_reference(&oci_config.reference)?;
    // An infinite polling stream is intended here
    Ok(Box::pin(stream_license_from_oci(oci_config, None)))
}

/// The license from an explicitly named entitlement artifact (`registry.artifacts.entitlement`):
/// no discovery, the reference is polled as given.
pub(crate) fn create_oci_entitlement_license_stream(
    oci_config: OciConfig,
) -> Result<OciLicenseStream, anyhow::Error> {
    validate_oci_reference(&oci_config.reference)?;
    let entitlement_reference: Reference = oci_config.reference.parse()?;
    Ok(Box::pin(stream_license_from_oci(
        oci_config,
        Some(entitlement_reference),
    )))
}

/// The repository the entitlement lives in, next to the graph repository: `entitlements/<id>`
/// under whatever path prefix the graph repository has. A registry that mounts Apollo's
/// repositories under a prefix (a pull-through cache at `mirror/apollo-remote/<graph>`) holds the
/// entitlement under that same prefix.
fn entitlement_repository(graph_repository: &str, entitlement_id: &str) -> String {
    match graph_repository.rsplit_once('/') {
        Some((prefix, _graph)) => format!("{prefix}/entitlements/{entitlement_id}"),
        None => format!("entitlements/{entitlement_id}"),
    }
}

fn stream_license_from_oci(
    oci_config: OciConfig,
    explicit_entitlement: Option<Reference>,
) -> impl Stream<Item = Result<Option<License>, OciError>> {
    let (sender, receiver) = channel(2);

    // Build an async task to poll for the license
    let task = async move {
        let mut entitlement_id: String = String::new();
        let mut last_entitlement_digest: Option<String> = None;
        let mut polling_time = oci_config.poll_interval;

        // Prepare the client for reuse across fetches
        let graph_reference: Reference = match oci_config.reference.as_str().parse() {
            Ok(reference) => reference,
            Err(err) => {
                let _ = sender.send(Err(OciError::from(err))).await;
                return;
            }
        };
        let protocol = oci_config.client_protocol();

        #[derive(PartialEq, Eq, Debug)]
        enum GraphManifestState {
            Unread,
            MissingAnnotation,
            HasAnnotation,
        }
        // An explicit entitlement reference needs no discovery.
        let mut graph_manifest_state = if explicit_entitlement.is_some() {
            GraphManifestState::HasAnnotation
        } else {
            GraphManifestState::Unread
        };

        loop {
            // Registry credentials can expire between polls (a mirror's docker credential
            // helper hands out short-lived tokens), and the client caches the first
            // credential it exchanged per registry, so both are rebuilt every poll, as the
            // schema fetch does on every call.
            let auth = build_auth(&graph_reference, oci_config.apollo_key.as_deref());
            let mut client = Client::new(ClientConfig {
                protocol: oci_config.client_protocol(),
                ..Default::default()
            });
            tracing::debug!(
                "fetching license from oci over {:?}, auth anonymous? {:?}",
                protocol,
                auth == RegistryAuth::Anonymous
            );

            match graph_manifest_state {
                // Step 1: Fetch the graph manifest to get the entitlement id
                // This value will not change once discovered
                GraphManifestState::Unread | GraphManifestState::MissingAnnotation => {
                    match fetch_entitlement_id(&mut client, &auth, &graph_reference).await {
                        // Entitlement ID was discovered. Fall straight through to Step 2
                        // in this same iteration instead of waiting a full `poll_interval`
                        // for the next one — otherwise the very first license fetch is
                        // needlessly delayed by up to `poll_interval` (30s by default)
                        // after a successful discovery.
                        Ok(Some(id)) => {
                            entitlement_id = id;
                            graph_manifest_state = GraphManifestState::HasAnnotation;
                            continue;
                        }
                        // There is no annotation on the graph manifest
                        // Let the router retry, but running in an unlicensed state
                        Ok(None) => {
                            tracing::info!(
                                "graph artifact manifest has no entitlement identifier annotation; the router runs unlicensed until the graph is republished"
                            );

                            // If we haven't already seen the graph manifest have no annotation, then announce this
                            // by sending a None to signal that the Router should start unlicensed
                            // Only announce the first time
                            if !(graph_manifest_state == GraphManifestState::MissingAnnotation
                                && entitlement_id.is_empty())
                                // Send the signal, and if `send()` returns an error, log it
                                && let Err(e) = sender.send(Ok(None)).await
                            {
                                tracing::debug!(
                                    "failed to send error to oci stream. This is likely to be because the router is shutting down: {e}"
                                );
                                break;
                            }
                            graph_manifest_state = GraphManifestState::MissingAnnotation;
                        }
                        // Error fetching the entitlement id: transient (network, auth, 5xx),
                        // so surface it and retry discovery next tick rather than silently
                        // de-licensing the router.
                        Err(err) => {
                            tracing::debug!(
                                "error fetching the entitlement id from the graph artifact manifest, will retry: {err}"
                            );
                            if let Some(retry_after) = parse_rate_limit_error(&err) {
                                polling_time = retry_after.max(Duration::from_secs(10));
                            }
                            graph_manifest_state = GraphManifestState::Unread;
                            if let Err(e) = sender.send(Err(err)).await {
                                tracing::debug!(
                                    "failed to send error to oci stream. This is likely to be because the router is shutting down: {e}"
                                );
                                break;
                            }
                        }
                    };
                }
                // Step 2: Poll the entitlement artifact's `latest` tag and fetch the license
                GraphManifestState::HasAnnotation => {
                    // Build the license Reference
                    let license_reference = match &explicit_entitlement {
                        Some(reference) => reference.clone(),
                        None => Reference::with_tag(
                            graph_reference.registry().to_string(),
                            entitlement_repository(graph_reference.repository(), &entitlement_id),
                            "latest".to_string(),
                        ),
                    };

                    // Compare the old entitlement digest to the new one
                    // Retry if digest not found, otherwise Error
                    match fetch_manifest_digest_from_reference(
                        &auth,
                        &client,
                        &license_reference,
                        "entitlement",
                    )
                    .await
                    {
                        Ok(current_digest) => {
                            if last_entitlement_digest.as_deref() == Some(current_digest.as_str()) {
                                tracing::debug!(
                                    "oci manifest digest for enititlement unchanged, skip fetching license"
                                );
                            } else {
                                tracing::debug!(
                                    "oci manifest digest for enititlement changed, fetch license"
                                );

                                // Fetch the entitlement
                                match fetch_license_from_reference(
                                    &mut client,
                                    &auth,
                                    &license_reference,
                                    Some(&oci_config),
                                )
                                .await
                                {
                                    Ok(license) => {
                                        tracing::debug!("fetched license from oci registry");

                                        // Send license
                                        if let Err(e) = sender.send(Ok(Some(license))).await {
                                            tracing::debug!(
                                                "failed to send license to stream. This is likely to be because the router is shutting down: {e}"
                                            );
                                            break;
                                        } else {
                                            // Update the digest if the license fetch was successful
                                            last_entitlement_digest = Some(current_digest);
                                        }
                                    }
                                    Err(err) if err.is_missing_entitlement_layer() => {
                                        tracing::warn!("{err}; the router will run unlicensed");
                                        if let Err(e) = sender.send(Err(err)).await {
                                            tracing::debug!(
                                                "failed to send error to oci stream, router is likely shutting down: {e}"
                                            );
                                            break;
                                        }
                                        // Update the digest so that if the entitlement layer gets added later,
                                        // this can trigger a new fetch
                                        last_entitlement_digest = Some(current_digest);
                                    }
                                    Err(err) => {
                                        tracing::debug!(error = %err, "failed to fetch license");
                                        if let Some(retry_after) = parse_rate_limit_error(&err) {
                                            polling_time = retry_after.max(Duration::from_secs(10));
                                        }
                                        if let Err(e) = sender.send(Err(err)).await {
                                            tracing::debug!(
                                                "failed to send error to oci stream. This is likely to be because the router is shutting down: {e}"
                                            );
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        // Entitlement artifact not found
                        Err(err) if err.is_transient_not_found() => {
                            // Expected during rollout (not yet backfilled, or no access; the
                            // proxy serves both as a 404). Never a revocation signal, so the
                            // current license state is left untouched and the poll retries.
                            tracing::debug!(
                                "entitlement artifact not yet available (404); retrying on the next poll"
                            );
                        }
                        // A different error occured
                        Err(err) => {
                            tracing::debug!("failed to fetch oci manifest digest for entitlement");
                            if let Some(retry_after) = parse_rate_limit_error(&err) {
                                polling_time = retry_after.max(Duration::from_secs(10)); // Minimum 10 second backoff
                            }
                            if let Err(e) = sender.send(Err(err)).await {
                                tracing::debug!(
                                    "failed to send error to oci stream. This is likely to be because the router is shutting down: {e}"
                                );
                                break;
                            }
                        }
                    }
                }
            }
            // Repeat the fetch every polling_interval
            tokio::time::sleep(polling_time).await;
            polling_time = oci_config.poll_interval;
        }
    };

    // Here we drop the JoinHandle that tokio::task::spawn returns in order to explicitly
    // detach it from this function since the stream is intended to outlive the function call
    drop(tokio::task::spawn(task.with_current_subscriber()));
    ReceiverStream::new(receiver).boxed()
}

async fn fetch_license_from_reference(
    client: &mut Client,
    auth: &RegistryAuth,
    reference: &Reference,
    oci_config: Option<&OciConfig>,
) -> Result<License, OciError> {
    tracing::debug!("pulling oci manifest for license");
    let (manifest, _) =
        fetch_oci_manifest(client, auth, reference, oci_config, "entitlement").await?;

    let license_layer = manifest
        .layers
        .iter()
        .find(|layer| layer.media_type == ENTITLEMENT_MEDIA_TYPE);

    let license_layer = match license_layer {
        Some(layer) => layer.clone(),
        None => {
            // A manifest with no entitlement layer is malformed, not "not yet
            // present but could be in the future" — surface it as an error
            // rather than silently retrying forever or defaulting.
            tracing::warn!(
                "no entitlement layer found in oci manifest, unable to fetch an entitlement"
            );
            return Err(OciError::LayerNotFound(ENTITLEMENT_MEDIA_TYPE.to_string()));
        }
    };

    tracing::debug!("pulling oci blob for license layer");
    let license_blob_bytes =
        fetch_oci_blob(client, reference, &license_layer, "entitlement").await?;

    // Convert the license blob bytes into a License object (assuming it's json)
    let jwt = String::from_utf8(license_blob_bytes)?;
    let license: License = jwt.parse::<License>()?;

    Ok(license)
}

/// Mock-registry helpers shared between this module's tests and the persisted query manifest
/// poller's tests (which exercise the OCI manifest source end to end).
#[cfg(test)]
pub(crate) mod test_helpers {
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::time::Duration;

    use futures::future::join_all;
    use oci_client::Reference;
    use oci_client::client::ImageLayer;
    use oci_client::manifest::IMAGE_MANIFEST_MEDIA_TYPE;
    use oci_client::manifest::OCI_IMAGE_MEDIA_TYPE;
    use oci_client::manifest::OciDescriptor;
    use oci_client::manifest::OciImageManifest;
    use oci_client::manifest::OciManifest;
    use sha2::Digest;
    use sha2::Sha256;
    use url::Url;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    use super::APOLLO_PERSISTED_QUERY_CHUNK_MEDIA_TYPE;
    use super::OciConfig;
    use super::RegistryAuthMode;

    pub(crate) fn calculate_manifest_digest(manifest: &OciManifest) -> String {
        let manifest_bytes = serde_json::to_vec(manifest).unwrap();
        let hash = Sha256::digest(&manifest_bytes);
        format!("sha256:{}", hex::encode(hash))
    }

    pub(crate) fn mock_oci_config_with_reference(reference: String) -> OciConfig {
        OciConfig {
            apollo_key: Some("test-api-key".to_string()),
            reference: reference.clone(),
            hot_reload: false,
            poll_interval: Duration::from_millis(10),
            use_ssl: false,
            auth: RegistryAuthMode::Auto,
        }
    }

    /// Gzip-compress bytes the way the graph artifact writer stores persisted query chunks.
    pub(crate) fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    /// A persisted query chunk layer as it appears on a graph artifact image: gzipped JSON
    /// under the persisted query chunk media type.
    pub(crate) fn pq_chunk_layer(chunk_json: &str) -> ImageLayer {
        ImageLayer {
            data: gzip(chunk_json.as_bytes()).into(),
            media_type: APOLLO_PERSISTED_QUERY_CHUNK_MEDIA_TYPE.to_string(),
            annotations: None,
        }
    }

    pub(crate) async fn setup_mocks(
        mock_server: &MockServer,
        layers: Vec<ImageLayer>,
        manifest_annotations: Option<BTreeMap<String, String>>,
    ) -> Reference {
        let graph_id = "test-graph-id";
        let reference = "latest";

        let layer_descriptors = join_all(layers.iter().map(async |layer| {
            let blob_digest = layer.sha256_digest();
            let blob_url = Url::parse(&format!(
                "{}/v2/{graph_id}/blobs/{blob_digest}",
                mock_server.uri()
            ))
            .expect("url must be valid");
            Mock::given(method("GET"))
                .and(path(blob_url.path()))
                .respond_with(
                    ResponseTemplate::new(200)
                        .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                        .set_body_bytes(layer.data.clone()),
                )
                .mount(mock_server)
                .await;
            OciDescriptor {
                media_type: layer.media_type.clone(),
                digest: blob_digest,
                size: layer.data.len().try_into().unwrap(),
                urls: None,
                annotations: None,
                artifact_type: None,
            }
        }))
        .await;

        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");
        let oci_manifest = OciManifest::Image(OciImageManifest {
            schema_version: 2,
            media_type: Some(IMAGE_MANIFEST_MEDIA_TYPE.to_string()),
            config: Default::default(),
            layers: layer_descriptors,
            subject: None,
            artifact_type: None,
            annotations: manifest_annotations,
        });
        let manifest_digest = calculate_manifest_digest(&oci_manifest);

        // Set up HEAD request for manifest digest (used by fetch_oci_manifest_digest)
        let _ = Mock::given(method("HEAD"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", manifest_digest.clone())
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE),
            )
            .mount(mock_server)
            .await;

        // Set up GET request for full manifest (used by pull_image_manifest)
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(serde_json::to_vec(&oci_manifest).unwrap()),
            )
            .mount(mock_server)
            .await;

        format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::VecDeque;
    use std::str::FromStr;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use futures::StreamExt;
    use futures::future::join_all;
    use oci_client::client::ClientConfig;
    use oci_client::client::ClientProtocol;
    use oci_client::client::ImageLayer;
    use oci_client::errors::OciEnvelope;
    use oci_client::errors::OciError as OciApiError;
    use oci_client::manifest::IMAGE_MANIFEST_MEDIA_TYPE;
    use oci_client::manifest::OCI_IMAGE_MEDIA_TYPE;
    use oci_client::manifest::OciDescriptor;
    use oci_client::manifest::OciImageManifest;
    use oci_client::manifest::OciManifest;
    use parking_lot::Mutex;
    use sha2::Digest;
    use sha2::Sha256;
    use tokio::time::timeout;
    use url::Url;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::Request;
    use wiremock::Respond;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    use super::test_helpers::pq_chunk_layer;
    use super::*;

    // Same test JWT used by `license_enforcement::test_license_parse`. Signed
    // against the JWKS bundled at `src/uplink/license.jwks.json` via
    // `include_str!`, so this token verifies in any test in the crate.
    const TEST_LICENSE_JWT: &str = "eyJhbGciOiJFZERTQSJ9.eyJpc3MiOiJodHRwczovL3d3dy5hcG9sbG9ncmFwaHFsLmNvbS8iLCJzdWIiOiJhcG9sbG8iLCJhdWQiOiJTRUxGX0hPU1RFRCIsIndhcm5BdCI6MTY3NjgwODAwMCwiaGFsdEF0IjoxNjc4MDE3NjAwfQ.tXexfjZ2SQeqSwkWQ7zD4XBoxS_Hc5x7tSNJ3ln-BCL_GH7i3U9hsIgdRQTczCAjA_jjk34w39DeSV0nTc5WBw"; // gitleaks:allow

    fn calculate_manifest_digest(manifest: &OciManifest) -> String {
        let manifest_bytes = serde_json::to_vec(manifest).unwrap();
        let hash = Sha256::digest(&manifest_bytes);
        format!("sha256:{}", hex::encode(hash))
    }

    fn registry_error(code: OciErrorCode) -> OciDistributionError {
        OciDistributionError::RegistryError {
            envelope: OciEnvelope {
                errors: vec![OciApiError {
                    code,
                    message: "test error".to_string(),
                    detail: serde_json::Value::Null,
                }],
            },
            url: "https://example.com".to_string(),
        }
    }

    fn server_error(code: u16) -> OciDistributionError {
        OciDistributionError::ServerError {
            code,
            url: "https://example.com".to_string(),
            message: "test error".to_string(),
        }
    }

    #[rstest::rstest]
    // A manifest that exists but lacks the entitlement layer is malformed, not
    // "not yet present but could be in the future" — it won't fix itself on
    // the next poll, so it must surface as an error, not a quiet retry.
    #[case::layer_not_found_entitlement(
        OciError::LayerNotFound(ENTITLEMENT_MEDIA_TYPE.to_string()),
        false
    )]
    #[case::layer_not_found_schema(
        OciError::LayerNotFound(APOLLO_SCHEMA_MEDIA_TYPE.to_string()),
        false
    )]
    #[case::image_manifest_not_found(
        OciError::Distribution(OciDistributionError::ImageManifestNotFoundError(
            "no matching platform".to_string()
        )),
        true
    )]
    #[case::server_error_404(OciError::Distribution(server_error(404)), true)]
    #[case::server_error_403(OciError::Distribution(server_error(403)), false)]
    #[case::server_error_500(OciError::Distribution(server_error(500)), false)]
    #[case::registry_error_manifest_unknown(
        OciError::Distribution(registry_error(OciErrorCode::ManifestUnknown)),
        true
    )]
    #[case::registry_error_name_unknown(
        OciError::Distribution(registry_error(OciErrorCode::NameUnknown)),
        true
    )]
    #[case::registry_error_denied(
        OciError::Distribution(registry_error(OciErrorCode::Denied)),
        false
    )]
    #[case::registry_error_unauthorized(
        OciError::Distribution(registry_error(OciErrorCode::Unauthorized)),
        false
    )]
    #[case::registry_error_toomanyrequests(
        OciError::Distribution(registry_error(OciErrorCode::Toomanyrequests)),
        false
    )]
    #[case::unauthorized_error(
        OciError::Distribution(OciDistributionError::UnauthorizedError {
            url: "https://example.com".to_string(),
        }),
        false
    )]
    #[case::authentication_failure(
        OciError::Distribution(OciDistributionError::AuthenticationFailure(
            "bad credentials".to_string()
        )),
        false
    )]
    fn is_transient_not_found_cases(#[case] error: OciError, #[case] expected: bool) {
        assert_eq!(
            error.is_transient_not_found(),
            expected,
            "unexpected is_transient_not_found() for {error:?}"
        );
    }

    #[rstest::rstest]
    #[case::missing_entitlement_layer(
        OciError::LayerNotFound(ENTITLEMENT_MEDIA_TYPE.to_string()),
        true
    )]
    #[case::missing_schema_layer(
        OciError::LayerNotFound(APOLLO_SCHEMA_MEDIA_TYPE.to_string()),
        false
    )]
    #[case::server_error_404(OciError::Distribution(server_error(404)), false)]
    #[case::image_manifest_not_found(
        OciError::Distribution(OciDistributionError::ImageManifestNotFoundError(
            "no matching platform".to_string()
        )),
        false
    )]
    fn is_missing_entitlement_layer_cases(#[case] error: OciError, #[case] expected: bool) {
        assert_eq!(
            error.is_missing_entitlement_layer(),
            expected,
            "unexpected is_missing_entitlement_layer() for {error:?}"
        );
    }

    fn mock_oci_config_with_reference(reference: String) -> OciConfig {
        OciConfig {
            apollo_key: Some("test-api-key".to_string()),
            reference: reference.clone(),
            hot_reload: false,
            poll_interval: Duration::from_millis(10),
            use_ssl: false,
            auth: RegistryAuthMode::Auto,
        }
    }

    struct SchemaLayerManifest {
        oci_manifest: OciManifest,
        manifest_digest: String,
        blob_digest: String,
        schema_data: Vec<u8>,
    }

    fn create_manifest_from_schema_layer(
        schema_data: &str,
        annotations: Option<BTreeMap<String, String>>,
    ) -> SchemaLayerManifest {
        let schema_layer = ImageLayer {
            data: schema_data.to_string().into(),
            media_type: APOLLO_SCHEMA_MEDIA_TYPE.to_string(),
            annotations: None,
        };
        let blob_digest = schema_layer.sha256_digest();
        let oci_manifest = OciManifest::Image(OciImageManifest {
            schema_version: 2,
            media_type: Some(IMAGE_MANIFEST_MEDIA_TYPE.to_string()),
            config: Default::default(),
            layers: vec![OciDescriptor {
                media_type: schema_layer.media_type.clone(),
                digest: blob_digest.clone(),
                size: schema_layer.data.len().try_into().unwrap(),
                urls: None,
                annotations: None,
                artifact_type: None,
            }],
            subject: None,
            artifact_type: None,
            annotations,
        });
        let manifest_digest = calculate_manifest_digest(&oci_manifest);
        SchemaLayerManifest {
            oci_manifest,
            manifest_digest,
            blob_digest,
            schema_data: schema_layer.data.to_vec(),
        }
    }

    struct LicenseLayerManifest {
        oci_manifest: OciManifest,
        manifest_digest: String,
        blob_digest: String,
        license_data: Vec<u8>,
    }

    fn create_manifest_from_license_layer(
        license_data: &[u8],
        annotations: Option<BTreeMap<String, String>>,
    ) -> LicenseLayerManifest {
        let license_layer = ImageLayer {
            data: license_data.to_owned().into(),
            media_type: ENTITLEMENT_MEDIA_TYPE.to_string(),
            annotations: None,
        };
        let blob_digest = license_layer.sha256_digest();
        let oci_manifest = OciManifest::Image(OciImageManifest {
            schema_version: 2,
            media_type: Some(IMAGE_MANIFEST_MEDIA_TYPE.to_string()),
            config: Default::default(),
            layers: vec![OciDescriptor {
                media_type: license_layer.media_type.clone(),
                digest: blob_digest.clone(),
                size: license_layer.data.len().try_into().unwrap(),
                ..Default::default()
            }],
            subject: None,
            artifact_type: None,
            annotations,
        });
        let manifest_digest = calculate_manifest_digest(&oci_manifest);
        LicenseLayerManifest {
            oci_manifest,
            manifest_digest,
            blob_digest,
            license_data: license_layer.data.into(),
        }
    }

    const TEST_ENTITLEMENT_ID: &str = "test-entitlement-id";

    fn entitlement_annotations(entitlement_id: &str) -> BTreeMap<String, String> {
        let mut annotations = BTreeMap::new();
        annotations.insert(
            APOLLO_MANIFEST_ENTITLEMENT_ID_ANNOTATION.to_string(),
            entitlement_id.to_string(),
        );
        annotations
    }

    struct GraphManifestWithEntitlement {
        oci_manifest: OciManifest,
        manifest_digest: String,
    }

    /// Build the graph@variant manifest `fetch_license_oci` reads first: it carries
    /// no schema layer, only the entitlement id annotation used to locate the
    /// entitlement's own manifest.
    fn create_graph_manifest_with_entitlement_id(
        entitlement_id: &str,
        extra_annotations: Option<BTreeMap<String, String>>,
    ) -> GraphManifestWithEntitlement {
        let mut annotations = entitlement_annotations(entitlement_id);
        if let Some(extra) = extra_annotations {
            annotations.extend(extra);
        }
        let oci_manifest = OciManifest::Image(OciImageManifest {
            schema_version: 2,
            media_type: Some(IMAGE_MANIFEST_MEDIA_TYPE.to_string()),
            config: Default::default(),
            layers: vec![],
            subject: None,
            artifact_type: None,
            annotations: Some(annotations),
        });
        let manifest_digest = calculate_manifest_digest(&oci_manifest);
        GraphManifestWithEntitlement {
            oci_manifest,
            manifest_digest,
        }
    }

    struct SequentialManifestDigests {
        digests: Mutex<VecDeque<String>>,
    }

    impl Respond for SequentialManifestDigests {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            let digest = self
                .digests
                .lock()
                .pop_front()
                .expect("should have enough digests");
            ResponseTemplate::new(200)
                .append_header("Docker-Content-Digest", digest)
                .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
        }
    }

    struct SequentialManifests {
        manifests: Mutex<VecDeque<(String, Vec<u8>)>>,
    }

    impl Respond for SequentialManifests {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            let (digest, body) = self
                .manifests
                .lock()
                .pop_front()
                .expect("should have enough manifests");
            ResponseTemplate::new(200)
                .append_header("Docker-Content-Digest", digest)
                .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                .set_body_bytes(body)
        }
    }

    #[test]
    fn test_build_auth_apollo_registry() {
        // Create a reference for an Apollo registry
        let reference: Reference = "registry.apollographql.com/my-graph:latest"
            .parse()
            .unwrap();
        let apollo_key = "test-api-key".to_string();

        // Call build_auth
        let auth = build_auth(&reference, Some(&apollo_key), RegistryAuthMode::Auto);

        // Check that it returns the correct RegistryAuth
        match auth {
            RegistryAuth::Basic(username, password) => {
                assert_eq!(username, APOLLO_REGISTRY_USERNAME);
                assert_eq!(password, apollo_key);
            }
            _ => panic!("expected basic authentication, got something else"),
        }
    }

    #[test]
    fn test_build_auth_apollo_registry_no_key() {
        // An Apollo registry reference with no key falls through to the
        // docker-credential/anonymous path rather than panicking.
        let reference: Reference = "registry.apollographql.com/my-graph:latest"
            .parse()
            .unwrap();

        let auth = build_auth(&reference, None, RegistryAuthMode::Auto);

        if let RegistryAuth::Basic(username, _) = auth {
            assert_ne!(username, APOLLO_REGISTRY_USERNAME);
        }
    }

    #[test]
    fn test_build_auth_non_apollo_registry() {
        // Create a reference for a non-Apollo registry
        let reference: Reference = "docker.io/library/alpine:latest".parse().unwrap();
        let apollo_key = "test-api-key".to_string();

        // Mock the docker_credential::get_credential function
        // Since we can't easily mock this in Rust without additional libraries,
        // we'll just verify that it doesn't return the Apollo registry auth
        let auth = build_auth(&reference, Some(&apollo_key), RegistryAuthMode::Auto);

        // Check that it doesn't return the Apollo registry auth
        if let RegistryAuth::Basic(username, _) = auth {
            assert_ne!(username, "apollo_registry");
        }
    }

    #[test]
    fn test_build_auth_non_apollo_registry_no_key() {
        // A non-Apollo registry reference with no APOLLO_KEY set should not
        // require one; it falls through to docker-credential/anonymous auth.
        let reference: Reference = "docker.io/library/alpine:latest".parse().unwrap();

        let auth = build_auth(&reference, None, RegistryAuthMode::Auto);

        if let RegistryAuth::Basic(username, _) = auth {
            assert_ne!(username, "apollo_registry");
        }
    }

    #[test]
    fn test_is_apollo_graph_artifact_reference() {
        assert!(is_apollo_graph_artifact_reference(
            "registry.apollographql.com/my-graph:latest"
        ));
        assert!(is_apollo_graph_artifact_reference(
            "artifact.api.apollographql.com/my-graph:latest"
        ));
        assert!(!is_apollo_graph_artifact_reference(
            "docker.io/library/alpine:latest"
        ));
        assert!(!is_apollo_graph_artifact_reference(
            "ghcr.io/my-org/my-graph:latest"
        ));
    }

    fn generate_manifest_annotations(launch_id: Option<&str>) -> BTreeMap<String, String> {
        let mut manifest_annotations = BTreeMap::new();

        if let Some(lid) = launch_id {
            manifest_annotations.insert(
                APOLLO_MANIFEST_LAUNCH_ID_ANNOTATION.to_string(),
                lid.to_string(),
            );
        }

        manifest_annotations
    }

    fn schema_layer(data: &str) -> ImageLayer {
        ImageLayer::new(data.to_string(), APOLLO_SCHEMA_MEDIA_TYPE.to_string(), None)
    }

    fn license_layer(data: impl Into<bytes::Bytes>) -> ImageLayer {
        ImageLayer::new(data, ENTITLEMENT_MEDIA_TYPE.to_string(), None)
    }

    fn unrelated_layer() -> ImageLayer {
        ImageLayer::new("foo_bar".to_string(), "foo_bar".to_string(), None)
    }

    async fn setup_mocks(
        mock_server: &MockServer,
        layers: Vec<ImageLayer>,
        manifest_annotations: Option<BTreeMap<String, String>>,
    ) -> Reference {
        setup_mocks_with_repository(mock_server, "test-graph-id", layers, manifest_annotations)
            .await
    }

    /// Mount the graph@variant manifest (with the entitlement id annotation) and
    /// the entitlement's own manifest + blob(s), matching the two round trips
    /// `stream_license_from_oci` now makes: it fetches the graph manifest first to
    /// discover the entitlement id, then fetches the entitlement's manifest
    /// under the `entitlements/{entitlement_id}` repository. Returns the graph
    /// `Reference` to point `stream_license_from_oci` at.
    async fn setup_license_mocks(
        mock_server: &MockServer,
        entitlement_id: &str,
        license_layers: Vec<ImageLayer>,
    ) -> Reference {
        let graph_reference = setup_mocks_with_repository(
            mock_server,
            "test-graph-id",
            vec![],
            Some(entitlement_annotations(entitlement_id)),
        )
        .await;
        setup_mocks_with_repository(
            mock_server,
            &format!("entitlements/{entitlement_id}"),
            license_layers,
            None,
        )
        .await;
        graph_reference
    }

    async fn setup_mocks_with_repository(
        mock_server: &MockServer,
        graph_id: &str,
        layers: Vec<ImageLayer>,
        manifest_annotations: Option<BTreeMap<String, String>>,
    ) -> Reference {
        let reference = "latest";

        let layer_descriptors = join_all(layers.iter().map(async |layer| {
            let blob_digest = layer.sha256_digest();
            let blob_url = Url::parse(&format!(
                "{}/v2/{graph_id}/blobs/{blob_digest}",
                mock_server.uri()
            ))
            .expect("url must be valid");
            Mock::given(method("GET"))
                .and(path(blob_url.path()))
                .respond_with(
                    ResponseTemplate::new(200)
                        .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                        .set_body_bytes(layer.data.clone()),
                )
                .mount(mock_server)
                .await;
            OciDescriptor {
                media_type: layer.media_type.clone(),
                digest: blob_digest,
                size: layer.data.len().try_into().unwrap(),
                urls: None,
                annotations: None,
                artifact_type: None,
            }
        }))
        .await;

        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");
        let oci_manifest = OciManifest::Image(OciImageManifest {
            schema_version: 2,
            media_type: Some(IMAGE_MANIFEST_MEDIA_TYPE.to_string()),
            config: Default::default(),
            layers: layer_descriptors,
            subject: None,
            artifact_type: None,
            annotations: manifest_annotations,
        });
        let manifest_digest = calculate_manifest_digest(&oci_manifest);

        // Set up HEAD request for manifest digest (used by fetch_oci_manifest_digest)
        let _ = Mock::given(method("HEAD"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", manifest_digest.clone())
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE),
            )
            .mount(mock_server)
            .await;

        // Set up GET request for full manifest (used by pull_image_manifest)
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(serde_json::to_vec(&oci_manifest).unwrap()),
            )
            .mount(mock_server)
            .await;

        format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid")
    }

    #[rstest::rstest]
    #[case::single_layer(vec![schema_layer("test schema")], Some("test schema"))]
    #[case::extra_layers(vec![schema_layer("test schema"), unrelated_layer()], Some("test schema"))]
    #[case::missing_layer(vec![unrelated_layer()], None)]
    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_schema_from_reference_cases(
        #[case] layers: Vec<ImageLayer>,
        #[case] expected_schema: Option<&str>,
    ) {
        let mock_server = &MockServer::start().await;
        let mut client = Client::new(ClientConfig {
            protocol: ClientProtocol::Http,
            ..Default::default()
        });
        let image_reference = setup_mocks(mock_server, layers, None).await;
        let result = fetch_schema_from_reference(
            &mut client,
            &RegistryAuth::Anonymous,
            &image_reference,
            None,
        )
        .await;

        match expected_schema {
            Some(schema) => {
                assert_eq!(result.expect("failed to fetch oci bundle").schema, schema);
            }
            None => {
                let err = result.expect_err("expect can't fetch oci bundle");
                assert!(
                    matches!(err, OciError::LayerNotFound(_)),
                    "expected LayerNotFound, got {err:?}"
                );
            }
        }
    }

    fn assert_license_fetch_success(result: Result<License, OciError>) {
        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");
        assert_eq!(
            result.expect("failed to fetch license").claims,
            expected.claims
        );
    }

    fn assert_license_fetch_missing_layer_is_error(result: Result<License, OciError>) {
        // A manifest with no entitlement layer is malformed, not "not yet
        // present but could be in the future" (see `is_missing_entitlement_layer`),
        // so it must surface as an error rather than a silent default.
        let err = result.expect_err("missing entitlement layer should be an error, not a default");
        assert!(
            err.is_missing_entitlement_layer(),
            "expected a missing-entitlement-layer error, got {err:?}"
        );
    }

    fn assert_license_fetch_bad_utf8(result: Result<License, OciError>) {
        let err = result.expect_err("expected utf8 conversion error");
        assert!(
            matches!(err, OciError::LayerParse(_)),
            "expected LayerParse, got {err:?}"
        );
    }

    fn assert_license_fetch_bad_jwt(result: Result<License, OciError>) {
        let err = result.expect_err("expected JWT parse error");
        assert!(
            matches!(err, OciError::LicenseParse(_)),
            "expected LicenseParse, got {err:?}"
        );
    }

    #[rstest::rstest]
    #[case::success(vec![license_layer(TEST_LICENSE_JWT)], assert_license_fetch_success)]
    #[case::ignores_extra_layers(
        vec![license_layer(TEST_LICENSE_JWT), unrelated_layer()],
        assert_license_fetch_success
    )]
    #[case::missing_layer(vec![unrelated_layer()], assert_license_fetch_missing_layer_is_error)]
    // 0xFF/0xFE are not valid UTF-8 start bytes.
    #[case::bad_utf8(vec![license_layer(vec![0xFF, 0xFE, 0xFD])], assert_license_fetch_bad_utf8)]
    #[case::bad_jwt(vec![license_layer("not a jwt")], assert_license_fetch_bad_jwt)]
    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_license_from_reference_cases(
        #[case] layers: Vec<ImageLayer>,
        #[case] assert_result: fn(Result<License, OciError>),
    ) {
        let mock_server = &MockServer::start().await;
        let mut client = Client::new(ClientConfig {
            protocol: ClientProtocol::Http,
            ..Default::default()
        });
        let image_reference = setup_mocks(mock_server, layers, None).await;

        let result = fetch_license_from_reference(
            &mut client,
            &RegistryAuth::Anonymous,
            &image_reference,
            None,
        )
        .await;

        assert_result(result);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_success() {
        let mock_server = &MockServer::start().await;
        let image_reference = setup_license_mocks(
            mock_server,
            TEST_ENTITLEMENT_ID,
            vec![license_layer(TEST_LICENSE_JWT)],
        )
        .await;
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let results = stream_license_from_oci(oci_config, None)
            .take(1)
            .collect::<Vec<_>>()
            .await;

        assert_eq!(results.len(), 1);
        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");
        match &results[0] {
            Ok(Some(license)) => assert_eq!(license.claims, expected.claims),
            Ok(None) => panic!("expected a license, got the unlicensed marker"),
            Err(e) => panic!("expected success, got error: {e}"),
        }
    }

    #[test]
    fn entitlement_repository_keeps_the_graph_repository_prefix() {
        assert_eq!(
            entitlement_repository("test-graph-id", "abc"),
            "entitlements/abc"
        );
        assert_eq!(
            entitlement_repository("mirror/test-graph-id", "abc"),
            "mirror/entitlements/abc"
        );
        assert_eq!(
            entitlement_repository("mirror/apollo-remote/test-graph-id", "abc"),
            "mirror/apollo-remote/entitlements/abc"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_prefixed_mirror_keeps_prefix() {
        let mock_server = &MockServer::start().await;
        // A registry that mounts Apollo's repositories under a prefix (a pull-through cache)
        // holds the graph at mirror/<graph> and the entitlement at mirror/entitlements/<id>;
        // nothing is mounted at the registry root.
        let graph_reference = setup_mocks_with_repository(
            mock_server,
            "mirror/test-graph-id",
            vec![],
            Some(entitlement_annotations(TEST_ENTITLEMENT_ID)),
        )
        .await;
        setup_mocks_with_repository(
            mock_server,
            &format!("mirror/entitlements/{TEST_ENTITLEMENT_ID}"),
            vec![license_layer(TEST_LICENSE_JWT)],
            None,
        )
        .await;
        let oci_config = mock_oci_config_with_reference(graph_reference.to_string());

        let results = stream_license_from_oci(oci_config, None)
            .take(1)
            .collect::<Vec<_>>()
            .await;

        assert_eq!(results.len(), 1);
        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");
        match &results[0] {
            Ok(Some(license)) => assert_eq!(license.claims, expected.claims),
            Ok(None) => panic!("expected a license, got the unlicensed marker"),
            Err(e) => panic!("expected success, got error: {e}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_digest_unchanged_no_fetch() {
        let mock_server = &MockServer::start().await;
        let graph_id = "test-graph-id";
        let reference = "latest";
        let entitlement_id = "test-entitlement-id";
        let graph_manifest_info = create_graph_manifest_with_entitlement_id(entitlement_id, None);
        let entitlement_manifest_info =
            create_manifest_from_license_layer(TEST_LICENSE_JWT.as_bytes(), None);

        // Count blob (data) requests: should only fire on the first poll.
        let entitlement_blob_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/blobs/{}",
            mock_server.uri(),
            entitlement_manifest_info.blob_digest
        ))
        .expect("url must be valid");
        let blob_request_count = Arc::new(AtomicUsize::new(0));
        let blob_count = blob_request_count.clone();
        let license_data = entitlement_manifest_info.license_data;
        Mock::given(method("GET"))
            .and(path(entitlement_blob_url.path()))
            .respond_with(move |_request: &Request| {
                blob_count.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(license_data.clone())
            })
            .mount(mock_server)
            .await;

        let entitlement_manifest_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/manifests/{reference}",
            mock_server.uri()
        ))
        .expect("url must be valid");
        let _ = Mock::given(method("GET"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(
                        "Docker-Content-Digest",
                        &entitlement_manifest_info.manifest_digest,
                    )
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(
                        serde_json::to_vec(&entitlement_manifest_info.oci_manifest).unwrap(),
                    ),
            )
            .mount(mock_server)
            .await;

        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");

        // The graph manifest is discovered once (a GET, never a HEAD) and
        // never re-read afterward.
        let graph_manifest_request_count = Arc::new(AtomicUsize::new(0));
        let graph_manifest_count = graph_manifest_request_count.clone();
        let graph_manifest_body = serde_json::to_vec(&graph_manifest_info.oci_manifest).unwrap();
        let graph_manifest_digest = graph_manifest_info.manifest_digest.clone();
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(move |_request: &Request| {
                graph_manifest_count.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", &graph_manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(graph_manifest_body.clone())
            })
            .mount(mock_server)
            .await;

        // Increment a counter for HEAD (digest) requests against the
        // *entitlement* manifest: used below to prove the poll loop has
        // completed an additional unchanged-digest cycle.
        let entitlement_head_count = Arc::new(AtomicUsize::new(0));
        let head_count = entitlement_head_count.clone();
        let entitlement_digest = entitlement_manifest_info.manifest_digest.clone();
        let _ = Mock::given(method("HEAD"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(move |_request: &Request| {
                head_count.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", &entitlement_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
            })
            .mount(mock_server)
            .await;

        let image_reference = format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid");
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let mut stream = stream_license_from_oci(oci_config, None);

        // First poll: new digest, license should be fetched.
        let first_result = stream.next().await;
        assert!(first_result.is_some());
        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");
        match first_result.unwrap() {
            Ok(Some(license)) => assert_eq!(license.claims, expected.claims),
            Ok(None) => panic!("expected a license, got the unlicensed marker"),
            Err(e) => panic!("expected success, got error: {e}"),
        }
        assert_eq!(
            blob_request_count.load(Ordering::Relaxed),
            1,
            "Blob should be fetched once on first poll"
        );

        // Second poll: digest is unchanged, so blob should not be fetched again.
        // Wait for a second entitlement digest probe before asserting: the
        // polling loop is sequential (HEAD -> fetch -> sleep -> HEAD), so
        // once probe #2 has been observed, any blob fetch the second cycle
        // would have made has already been counted.
        let poll_completed = timeout(Duration::from_secs(5), async {
            while entitlement_head_count.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(
            poll_completed.is_ok(),
            "expected a second unchanged-digest poll within timeout"
        );
        assert_eq!(
            blob_request_count.load(Ordering::Relaxed),
            1,
            "Blob should not be fetched again when digest is unchanged"
        );
        assert_eq!(
            graph_manifest_request_count.load(Ordering::Relaxed),
            1,
            "Graph manifest should be fetched once and never re-read across poll cycles"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_digest_changed_fetches() {
        let mock_server = &MockServer::start().await;
        let graph_id = "test-graph-id";
        let reference = "latest";
        let entitlement_id = "test-entitlement-id";

        // The graph manifest is discovered once (a GET, never a HEAD) and
        // never re-read afterward.
        let graph_manifest_info = create_graph_manifest_with_entitlement_id(entitlement_id, None);
        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");
        let graph_manifest_request_count = Arc::new(AtomicUsize::new(0));
        let graph_manifest_count = graph_manifest_request_count.clone();
        let graph_manifest_body = serde_json::to_vec(&graph_manifest_info.oci_manifest).unwrap();
        let graph_manifest_digest = graph_manifest_info.manifest_digest.clone();
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(move |_request: &Request| {
                graph_manifest_count.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", &graph_manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(graph_manifest_body.clone())
            })
            .mount(mock_server)
            .await;

        // Two entitlement manifests with different annotations (different
        // digests) but the same license blob, to prove a changed
        // *entitlement* manifest digest triggers a refetch even though the
        // blob content is identical.
        let mut ann1 = BTreeMap::new();
        ann1.insert("v".to_string(), "1".to_string());
        let mut ann2 = BTreeMap::new();
        ann2.insert("v".to_string(), "2".to_string());
        let entitlement_manifest_info1 =
            create_manifest_from_license_layer(TEST_LICENSE_JWT.as_bytes(), Some(ann1));
        let entitlement_manifest_info2 =
            create_manifest_from_license_layer(TEST_LICENSE_JWT.as_bytes(), Some(ann2));
        assert_ne!(
            entitlement_manifest_info1.manifest_digest,
            entitlement_manifest_info2.manifest_digest
        );

        let entitlement_blob_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/blobs/{}",
            mock_server.uri(),
            entitlement_manifest_info1.blob_digest
        ))
        .expect("url must be valid");
        let blob_request_count = Arc::new(AtomicUsize::new(0));
        let blob_count = blob_request_count.clone();
        let license_data = entitlement_manifest_info1.license_data.clone();
        Mock::given(method("GET"))
            .and(path(entitlement_blob_url.path()))
            .respond_with(move |_request: &Request| {
                blob_count.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(license_data.clone())
            })
            .mount(mock_server)
            .await;

        let entitlement_manifest_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/manifests/{reference}",
            mock_server.uri()
        ))
        .expect("url must be valid");
        let _ = Mock::given(method("HEAD"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(SequentialManifestDigests {
                digests: Mutex::new(VecDeque::from([
                    entitlement_manifest_info1.manifest_digest.clone(),
                    entitlement_manifest_info2.manifest_digest.clone(),
                ])),
            })
            .expect(2..=3)
            .mount(mock_server)
            .await;
        let _ = Mock::given(method("GET"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(SequentialManifests {
                manifests: Mutex::new(VecDeque::from([
                    (
                        entitlement_manifest_info1.manifest_digest.clone(),
                        serde_json::to_vec(&entitlement_manifest_info1.oci_manifest).unwrap(),
                    ),
                    (
                        entitlement_manifest_info2.manifest_digest.clone(),
                        serde_json::to_vec(&entitlement_manifest_info2.oci_manifest).unwrap(),
                    ),
                ])),
            })
            .expect(2..=3)
            .mount(mock_server)
            .await;

        let image_reference = format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid");
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let mut stream = stream_license_from_oci(oci_config, None);
        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");

        // First poll: entitlement digest 1 is new → fetch.
        let first_result = stream.next().await;
        assert!(first_result.is_some());
        match first_result.unwrap() {
            Ok(Some(license)) => assert_eq!(license.claims, expected.claims),
            Ok(None) => panic!("expected a license, got the unlicensed marker"),
            Err(e) => panic!("expected success, got error: {e}"),
        }

        // Second poll: entitlement digest 2 differs → refetch.
        let second_result = stream.next().await;
        assert!(second_result.is_some());
        match second_result.unwrap() {
            Ok(Some(license)) => assert_eq!(license.claims, expected.claims),
            Ok(None) => panic!("expected a license, got the unlicensed marker"),
            Err(e) => panic!("expected success, got error: {e}"),
        }
        assert_eq!(
            blob_request_count.load(Ordering::Relaxed),
            2,
            "Blob should be fetched twice when manifest digest changes"
        );
        assert_eq!(
            graph_manifest_request_count.load(Ordering::Relaxed),
            1,
            "Graph manifest should be fetched once and never re-read across poll cycles, \
             even though the entitlement manifest changed"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_backoff_error_retry() {
        let mock_server = &MockServer::start().await;
        let graph_id = "test-graph-id";
        let reference = "latest";
        let entitlement_id = "test-entitlement-id";

        let graph_manifest_info = create_graph_manifest_with_entitlement_id(entitlement_id, None);
        let entitlement_manifest_info =
            create_manifest_from_license_layer(TEST_LICENSE_JWT.as_bytes(), None);

        let entitlement_blob_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/blobs/{}",
            mock_server.uri(),
            entitlement_manifest_info.blob_digest
        ))
        .expect("url must be valid");
        Mock::given(method("GET"))
            .and(path(entitlement_blob_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(entitlement_manifest_info.license_data.clone()),
            )
            .mount(mock_server)
            .await;

        let entitlement_manifest_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/manifests/{reference}",
            mock_server.uri()
        ))
        .expect("url must be valid");
        let _ = Mock::given(method("HEAD"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(
                        "Docker-Content-Digest",
                        &entitlement_manifest_info.manifest_digest,
                    )
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE),
            )
            .mount(mock_server)
            .await;
        let _ = Mock::given(method("GET"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(
                        "Docker-Content-Digest",
                        &entitlement_manifest_info.manifest_digest,
                    )
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(
                        serde_json::to_vec(&entitlement_manifest_info.oci_manifest).unwrap(),
                    ),
            )
            .mount(mock_server)
            .await;

        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");

        let oci_error_body = serde_json::json!({
            "errors": [{
                "code": "TOOMANYREQUESTS",
                "message": "pull request limit exceeded",
                "detail": { "retryAfter": 10 }
            }]
        });

        // Discovery (Step 1) only ever issues a GET against the graph
        // manifest, never a HEAD, so no HEAD mock is needed here.
        // First GET: 429 with Retry-After. Second GET: 200 with the graph manifest.
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(SequentialBackoffResponse {
                responses: Mutex::new(VecDeque::from([
                    ResponseTemplate::new(429)
                        .append_header("Retry-After", "10")
                        .append_header(http::header::CONTENT_TYPE, "application/json")
                        .set_body_json(&oci_error_body),
                    ResponseTemplate::new(200)
                        .append_header(
                            "Docker-Content-Digest",
                            &graph_manifest_info.manifest_digest,
                        )
                        .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                        .set_body_bytes(
                            serde_json::to_vec(&graph_manifest_info.oci_manifest).unwrap(),
                        ),
                ])),
            })
            .mount(mock_server)
            .await;

        let image_reference = format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid");
        let oci_config = OciConfig {
            apollo_key: Some("test-api-key".to_string()),
            reference: image_reference.to_string(),
            hot_reload: true,
            poll_interval: Duration::from_millis(10),
            use_ssl: false,
            auth: RegistryAuthMode::Auto,
        };

        let start_time = tokio::time::Instant::now();
        let mut stream = stream_license_from_oci(oci_config, None);

        // First stream item should be the 429 error.
        let result = timeout(Duration::from_secs(20), stream.next()).await;
        assert!(
            result.is_ok(),
            "Stream should produce an error within timeout"
        );
        let first_result = result.unwrap();
        assert!(
            first_result.is_some() && first_result.as_ref().unwrap().is_err(),
            "First result should be an error"
        );

        // Second item should be the successfully-parsed license after backoff.
        let result = timeout(Duration::from_secs(20), stream.next()).await;
        assert!(
            result.is_ok(),
            "Stream should produce a result after backoff within timeout"
        );
        let elapsed = start_time.elapsed();
        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");

        match result.unwrap() {
            Some(Ok(Some(license))) => assert_eq!(license.claims, expected.claims),
            Some(Ok(None)) => panic!("expected a license, got the unlicensed marker"),
            Some(Err(e)) => panic!("expected success after backoff retry, got error: {e}"),
            None => panic!("expected stream to yield a result"),
        }

        assert!(
            elapsed >= Duration::from_secs(10),
            "Should have slept for at least 10 seconds due to backoff, but elapsed time was {:?}",
            elapsed
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_oci_license_stream_valid_reference() {
        let mock_server = &MockServer::start().await;
        let image_reference = setup_license_mocks(
            mock_server,
            TEST_ENTITLEMENT_ID,
            vec![license_layer(TEST_LICENSE_JWT)],
        )
        .await;
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let result = create_oci_license_stream(oci_config);
        assert!(result.is_ok(), "valid reference should build a stream");

        let mut stream = result.unwrap();
        let first_result = stream.next().await;
        assert!(first_result.is_some(), "stream should yield a first item");

        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");
        match first_result.unwrap() {
            Ok(Some(license)) => assert_eq!(license.claims, expected.claims),
            Ok(None) => panic!("expected a license, got the unlicensed marker"),
            Err(e) => panic!("expected success, got error: {e}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_oci_license_stream_invalid_reference() {
        // Empty reference fails `validate_oci_reference`, so `create_oci_license_stream`
        // should surface the error rather than build a stream.
        let oci_config = mock_oci_config_with_reference(String::new());
        let result = create_oci_license_stream(oci_config);
        assert!(
            result.is_err(),
            "invalid reference should fail before building a stream"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_yields_error_and_continues() {
        // First blob GET returns 500, second returns the license. This proves
        // three things at once:
        //   1. an error fetching the license propagates as a stream Err item,
        //   2. the poll loop keeps running after emitting an error, and
        //   3. `last_entitlement_digest` is NOT updated on a failed fetch —
        //      otherwise the second poll would see an "unchanged" digest and
        //      skip refetching, and the stream would never emit an Ok item.
        let mock_server = &MockServer::start().await;
        let graph_id = "test-graph-id";
        let reference = "latest";
        let entitlement_id = "test-entitlement-id";
        let graph_manifest_info = create_graph_manifest_with_entitlement_id(entitlement_id, None);
        let entitlement_manifest_info =
            create_manifest_from_license_layer(TEST_LICENSE_JWT.as_bytes(), None);

        // The graph manifest is discovered once via a GET (never a HEAD) and
        // never re-read afterward.
        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(
                        "Docker-Content-Digest",
                        &graph_manifest_info.manifest_digest,
                    )
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(serde_json::to_vec(&graph_manifest_info.oci_manifest).unwrap()),
            )
            .mount(mock_server)
            .await;

        // Entitlement manifest HEAD/GET always succeed with the same digest.
        let entitlement_manifest_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/manifests/{reference}",
            mock_server.uri()
        ))
        .expect("url must be valid");
        let _ = Mock::given(method("HEAD"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(
                        "Docker-Content-Digest",
                        &entitlement_manifest_info.manifest_digest,
                    )
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE),
            )
            .mount(mock_server)
            .await;
        let _ = Mock::given(method("GET"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(
                        "Docker-Content-Digest",
                        &entitlement_manifest_info.manifest_digest,
                    )
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(
                        serde_json::to_vec(&entitlement_manifest_info.oci_manifest).unwrap(),
                    ),
            )
            .mount(mock_server)
            .await;

        // Entitlement blob GET fails once, then succeeds.
        let entitlement_blob_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/blobs/{}",
            mock_server.uri(),
            entitlement_manifest_info.blob_digest
        ))
        .expect("url must be valid");
        let license_data = entitlement_manifest_info.license_data.clone();
        let _ = Mock::given(method("GET"))
            .and(path(entitlement_blob_url.path()))
            .respond_with(SequentialBackoffResponse {
                responses: Mutex::new(VecDeque::from([
                    ResponseTemplate::new(500),
                    ResponseTemplate::new(200)
                        .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                        .set_body_bytes(license_data),
                ])),
            })
            .mount(mock_server)
            .await;

        let image_reference = format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid");
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let mut stream = stream_license_from_oci(oci_config, None);

        // Poll 1: blob 500 → stream emits Err.
        let first_result = timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("first item should arrive")
            .expect("stream should not have closed");
        let first_err = first_result.expect_err("expected first result to be an error");
        assert!(
            !first_err.is_transient_not_found(),
            "a 500 blob response should classify as transient, not not-found: {first_err:?}"
        );

        // Poll 2: same manifest digest, but because the previous fetch failed
        // `last_digest` is still None, so the stream re-fetches and succeeds.
        let second_result = timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("second item should arrive")
            .expect("stream should not have closed");
        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");
        match second_result {
            Ok(Some(license)) => assert_eq!(license.claims, expected.claims),
            Ok(None) => panic!("expected a license, got the unlicensed marker"),
            Err(e) => panic!("expected success after retry, got error: {e}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_missing_annotation_is_unlicensed_once() {
        // The graph manifest carries a launch id annotation but no
        // entitlement identifier annotation (a manifest built before
        // entitlement-over-OCI shipped). The stream must emit the unlicensed
        // marker once, then stay quiet on later polls while nothing changes.
        let mock_server = &MockServer::start().await;
        let image_reference = setup_mocks(
            mock_server,
            vec![],
            Some(generate_manifest_annotations(Some("launch-1"))),
        )
        .await;
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let mut stream = stream_license_from_oci(oci_config, None);

        let first_result = timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("stream should yield an item within timeout")
            .expect("stream should not have closed");
        assert!(
            first_result
                .expect("missing annotation should not be an error")
                .is_none(),
            "missing annotation must yield the unlicensed marker"
        );

        // The marker is emitted once on the transition into "missing
        // annotation", not resent on every rediscovery poll.
        let second = timeout(Duration::from_millis(200), stream.next()).await;
        assert!(
            second.is_err(),
            "no further items while the manifest keeps lacking the annotation"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_entitlement_not_found_is_quiet() {
        // The graph manifest resolves to an entitlement id, but nothing is
        // mounted under `entitlements/{id}` (not yet backfilled, or the key
        // lacks access; the proxy serves both as a 404). This is exactly
        // `is_transient_not_found`, so it must be a quiet retry — no item at
        // all, and never a revocation of an existing license.
        let mock_server = &MockServer::start().await;
        let entitlement_id = "not-yet-backfilled-id";
        let image_reference = setup_mocks_with_repository(
            mock_server,
            "test-graph-id",
            vec![],
            Some(entitlement_annotations(entitlement_id)),
        )
        .await;
        // Deliberately mount nothing under `entitlements/{entitlement_id}`.

        let oci_config = mock_oci_config_with_reference(image_reference.to_string());
        let mut stream = stream_license_from_oci(oci_config, None);

        let item = timeout(Duration::from_millis(300), stream.next()).await;
        assert!(
            item.is_err(),
            "a 404 for the entitlement artifact must not emit any item, got {item:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_entitlement_missing_layer_surfaces_error() {
        // The entitlement artifact resolves, but its manifest carries no
        // entitlement JWT layer (a malformed or incomplete publish). Unlike a
        // 404, this won't fix itself on the next poll, so it must surface as
        // a stream `Err`, not a quiet retry.
        let mock_server = &MockServer::start().await;
        let entitlement_id = "test-entitlement-id";
        let image_reference =
            setup_license_mocks(mock_server, entitlement_id, vec![unrelated_layer()]).await;

        let oci_config = mock_oci_config_with_reference(image_reference.to_string());
        let mut stream = stream_license_from_oci(oci_config, None);

        let first_result = timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("stream should yield an item within timeout")
            .expect("stream should not have closed");
        let err = first_result.expect_err("missing entitlement layer must surface as an error");
        assert!(
            err.is_missing_entitlement_layer(),
            "expected a missing-entitlement-layer error, got {err:?}"
        );

        // The entitlement digest still advances on this error (unlike a
        // transient failure), so the same still-missing-layer manifest must
        // not re-emit the error on every subsequent poll.
        let second = timeout(Duration::from_millis(300), stream.next()).await;
        assert!(
            second.is_err(),
            "no further items while the entitlement digest is unchanged, got {second:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_license_from_oci_recovers_after_layer_added() {
        // First entitlement manifest is missing the JWT layer (surfaces as
        // Err); a later republish adds it, producing a new digest. Proves
        // the sticky digest tracking on the missing-layer path doesn't
        // permanently wedge the router once the artifact is fixed.
        let mock_server = &MockServer::start().await;
        let graph_id = "test-graph-id";
        let reference = "latest";
        let entitlement_id = "test-entitlement-id";

        let graph_manifest_info = create_graph_manifest_with_entitlement_id(entitlement_id, None);
        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(
                        "Docker-Content-Digest",
                        &graph_manifest_info.manifest_digest,
                    )
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(serde_json::to_vec(&graph_manifest_info.oci_manifest).unwrap()),
            )
            .mount(mock_server)
            .await;

        // First entitlement manifest: no entitlement layer at all.
        let missing_layer = unrelated_layer();
        let missing_layer_manifest = OciManifest::Image(OciImageManifest {
            schema_version: 2,
            media_type: Some(IMAGE_MANIFEST_MEDIA_TYPE.to_string()),
            config: Default::default(),
            layers: vec![OciDescriptor {
                media_type: missing_layer.media_type.clone(),
                digest: missing_layer.sha256_digest(),
                size: missing_layer.data.len().try_into().unwrap(),
                ..Default::default()
            }],
            subject: None,
            artifact_type: None,
            annotations: None,
        });
        let missing_layer_digest = calculate_manifest_digest(&missing_layer_manifest);

        // Second entitlement manifest: layer added.
        let entitlement_manifest_info =
            create_manifest_from_license_layer(TEST_LICENSE_JWT.as_bytes(), None);
        assert_ne!(
            missing_layer_digest,
            entitlement_manifest_info.manifest_digest
        );

        let entitlement_manifest_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/manifests/{reference}",
            mock_server.uri()
        ))
        .expect("url must be valid");
        let _ = Mock::given(method("HEAD"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(SequentialManifestDigests {
                digests: Mutex::new(VecDeque::from([
                    missing_layer_digest.clone(),
                    entitlement_manifest_info.manifest_digest.clone(),
                ])),
            })
            .expect(2..=3)
            .mount(mock_server)
            .await;
        let _ = Mock::given(method("GET"))
            .and(path(entitlement_manifest_url.path()))
            .respond_with(SequentialManifests {
                manifests: Mutex::new(VecDeque::from([
                    (
                        missing_layer_digest.clone(),
                        serde_json::to_vec(&missing_layer_manifest).unwrap(),
                    ),
                    (
                        entitlement_manifest_info.manifest_digest.clone(),
                        serde_json::to_vec(&entitlement_manifest_info.oci_manifest).unwrap(),
                    ),
                ])),
            })
            .expect(2..=3)
            .mount(mock_server)
            .await;

        // Blob for the second (valid) manifest — never fetched while the
        // first (layer-less) manifest is current.
        let entitlement_blob_url = Url::parse(&format!(
            "{}/v2/entitlements/{entitlement_id}/blobs/{}",
            mock_server.uri(),
            entitlement_manifest_info.blob_digest
        ))
        .expect("url must be valid");
        Mock::given(method("GET"))
            .and(path(entitlement_blob_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(entitlement_manifest_info.license_data.clone()),
            )
            .mount(mock_server)
            .await;

        let image_reference = format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid");
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let mut stream = stream_license_from_oci(oci_config, None);

        // First poll: layer missing → Err.
        let first_result = timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("stream should yield an item within timeout")
            .expect("stream should not have closed");
        assert!(
            first_result
                .expect_err("missing entitlement layer must surface as an error")
                .is_missing_entitlement_layer(),
        );

        // Second poll: digest changed, layer now present → Ok(Some(license)).
        let second_result = timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("stream should yield a second item within timeout")
            .expect("stream should not have closed");
        let expected = License::from_str(TEST_LICENSE_JWT).expect("test JWT must parse");
        match second_result {
            Ok(Some(license)) => assert_eq!(license.claims, expected.claims),
            Ok(None) => panic!("expected a license, got the unlicensed marker"),
            Err(e) => panic!("expected recovery after the layer was added, got error: {e}"),
        }
    }

    #[rstest::rstest]
    #[case::external_registry("registry.apollographql.com/my-graph:latest")]
    #[case::docker_io("docker.io/library/alpine:latest")]
    #[case::invalid_reference_defaults_true("")]
    #[case::no_substring_match("localhost.example.com/my-graph:latest")]
    fn should_use_ssl_true(#[case] reference: &str) {
        assert!(should_use_ssl(reference));
    }

    #[rstest::rstest]
    #[case::localhost("localhost:5000/test-graph:latest")]
    #[case::loopback("127.0.0.1:5000/test-graph:latest")]
    #[case::dockerhost("dockerhost:5000/test-graph:latest")]
    fn should_use_ssl_false(#[case] reference: &str) {
        assert!(!should_use_ssl(reference));
    }

    #[rstest::rstest]
    #[case::comma_separated("host1,host2,host3", vec!["host1", "host2", "host3"])]
    #[case::with_whitespace(" host1 , host2 , host3 ", vec!["host1", "host2", "host3"])]
    #[case::empty_string("", vec![])]
    #[case::trailing_commas("host1,,host2,", vec!["host1", "host2"])]
    #[case::single_host("myregistry.local", vec!["myregistry.local"])]
    fn parse_unsecure_hosts_cases(#[case] input: &str, #[case] expected: Vec<&str>) {
        assert_eq!(parse_unsecure_hosts(input), expected);
    }

    #[rstest::rstest]
    #[case::exact("myregistry.local", &["myregistry.local"], true)]
    #[case::with_port("myregistry.local:5000", &["myregistry.local"], true)]
    #[case::no_match("other.registry.com", &["myregistry.local"], false)]
    #[case::empty_list("localhost", &[], false)]
    #[case::default_localhost("localhost", DEFAULT_UNSECURE_HOSTS, true)]
    #[case::default_localhost_port("localhost:5000", DEFAULT_UNSECURE_HOSTS, true)]
    #[case::default_loopback("127.0.0.1", DEFAULT_UNSECURE_HOSTS, true)]
    #[case::default_loopback_port("127.0.0.1:5000", DEFAULT_UNSECURE_HOSTS, true)]
    #[case::default_dockerhost("dockerhost", DEFAULT_UNSECURE_HOSTS, true)]
    #[case::default_dockerhost_port("dockerhost:5000", DEFAULT_UNSECURE_HOSTS, true)]
    #[case::default_docker_io("docker.io", DEFAULT_UNSECURE_HOSTS, false)]
    #[case::default_apollo("registry.apollographql.com", DEFAULT_UNSECURE_HOSTS, false)]
    #[case::no_substring("localhost.example.com", &["localhost"], false)]
    #[case::no_prefix_match("notlocalhost", &["localhost"], false)]
    #[case::custom_replaces_defaults("internal.registry.corp", &["internal.registry.corp"], true)]
    #[case::custom_port("internal.registry.corp:8080", &["internal.registry.corp"], true)]
    #[case::custom_missing_localhost("localhost", &["internal.registry.corp"], false)]
    #[case::ipv6_match("[::1]", &["::1"], true)]
    #[case::ipv6_match_port("[::1]:5000", &["::1"], true)]
    #[case::ipv6_no_match("localhost", &["::1"], false)]
    fn is_unsecure_host_cases(
        #[case] registry: &str,
        #[case] hosts: &[&str],
        #[case] expected: bool,
    ) {
        let hosts: Vec<String> = hosts.iter().map(|s| s.to_string()).collect();
        assert_eq!(is_unsecure_host(registry, &hosts), expected);
    }

    #[rstest::rstest]
    #[case::simple("localhost", "localhost")]
    #[case::simple_port("localhost:5000", "localhost")]
    #[case::ipv4("127.0.0.1", "127.0.0.1")]
    #[case::ipv4_port("127.0.0.1:5000", "127.0.0.1")]
    #[case::ipv6("[::1]", "::1")]
    #[case::ipv6_port("[::1]:5000", "::1")]
    #[case::domain_port("registry.example.com:443", "registry.example.com")]
    #[case::http_scheme("http://localhost:5000", "localhost")]
    #[case::http_ipv4("http://127.0.0.1:5000", "127.0.0.1")]
    #[case::https_scheme("https://registry.example.com", "registry.example.com")]
    #[case::https_port("https://registry.example.com:443", "registry.example.com")]
    #[case::https_path("https://registry.example.com/v2/repo", "registry.example.com")]
    #[case::http_path("http://localhost:5000/v2/my-graph/manifests/latest", "localhost")]
    #[case::http_ipv6("http://[::1]:5000", "::1")]
    fn extract_host_cases(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(extract_host(input), Some(expected.to_string()));
    }

    #[test]
    fn test_validate_oci_reference_valid_cases() {
        // Test valid digest references with different algorithms
        // Using full OCI reference format: registry/repo@algorithm:digest
        let valid_digest_refs = vec![
            "artifact.api.apollographql.com/my-graph@sha256:142067152bd8e2c1411c87ef872cb27d2d5053f55a5a70b00068c5789dc27682",
            "registry.example.com/repo@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "localhost:5000/my-repo@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "docker.io/library/alpine@sha256:1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd",
        ];

        for ref_str in valid_digest_refs {
            let result = validate_oci_reference(ref_str);
            assert!(
                result.is_ok(),
                "Digest reference '{}' should be valid",
                ref_str
            );
            let (reference, ref_type) = result.unwrap();
            assert_eq!(reference, ref_str);
            assert_eq!(ref_type, OciReferenceType::Digest);
        }

        // Test valid tag references
        // Using full OCI reference format: registry/repo:tag
        let valid_tag_refs = vec![
            "artifact.api.apollographql.com/my-graph:latest",
            "registry.example.com/repo:v1.0.0",
            "localhost:5000/my-repo:tag_name",
            "docker.io/library/alpine:tag-name",
            "registry.example.com/repo:tag.name",
            "registry.example.com/repo:v1_2_3",
            "registry.example.com/repo:a",
            // Leading underscore is allowed
            "registry.example.com/repo:_a",
            "registry.example.com/repo:22.04",
            "registry.example.com/repo:v1.2.3",
            "registry.example.com/repo:prod-build.1",
            "registry.example.com/repo:dev",
            "registry.example.com/repo:v0.0.0-alpha",
            "registry.example.com/repo:release-2025",
            "registry.example.com/repo:z",
            "registry.example.com/repo:LATEST",
            "registry.example.com/repo:ProdBuild",
            "registry.example.com/repo:RC_1",
            // Tags that look like digests (64 hex chars) are legal
            "registry.example.com/repo:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
            "registry.example.com/repo:test-9f86d081884c7d65",
        ];

        for ref_str in valid_tag_refs {
            let result = validate_oci_reference(ref_str);
            assert!(
                result.is_ok(),
                "Tag reference '{}' should be valid",
                ref_str
            );
            let (reference, ref_type) = result.unwrap();
            assert_eq!(reference, ref_str);
            assert_eq!(ref_type, OciReferenceType::Tag);
        }
    }

    #[test]
    fn test_validate_oci_reference_invalid_cases() {
        let invalid_references = vec![
            // Invalid reference, no registry (not covered by parse())
            "@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdeg",
            // Invalid OCI reference formats (covered by parse())
            "",
            // Invalid digest formats - invalid hex characters
            "registry.example.com/repo@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdeg",
            "registry.example.com/repo@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcde!",
            // Invalid digest formats - too long
            "registry.example.com/repo@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef1",
            // Invalid digest formats - invalid characters (spaces, dashes, colons)
            "registry.example.com/repo@sha256: 1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
            "registry.example.com/repo@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef ",
            "registry.example.com/repo@sha256:12345678-90abcdef-12345678-90abcdef-12345678-90abcdef-12345678-90abcdef",
            "registry.example.com/repo@sha256:12345678:90abcdef:12345678:90abcdef:12345678:90abcdef:12345678:90abcdef",
            // Invalid tag formats - starts with invalid character
            "registry.example.com/repo:-latest",
            "registry.example.com/repo:.123",
            "registry.example.com/repo:!boom",
            "registry.example.com/repo: latest",
            // Invalid tag formats - contains invalid chars
            "registry.example.com/repo:my tag",      // spaces
            "registry.example.com/repo:ver#1",       // # not allowed
            "registry.example.com/repo:hello/world", // / not allowed
            "registry.example.com/repo:alpha@beta",  // @ not allowed
            "registry.example.com/repo:tag?test",    // ? not allowed
            // Invalid tag formats - missing tag after colon
            "registry.example.com/repo:",
            "registry.example.com/repo::",
            // Invalid tag formats - tag exceeds max length (129 chars)
            "registry.example.com/repo:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ];

        for reference in invalid_references {
            let result = validate_oci_reference(reference);
            assert!(
                result.is_err(),
                "Reference '{}' should be invalid",
                reference
            );
        }
    }

    #[rstest::rstest]
    #[case::with_launch_id(
        Some(generate_manifest_annotations(Some("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"))),
        Some("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string())
    )]
    #[case::no_manifest_annotations(None, None)]
    #[case::manifest_without_launch_id(Some(generate_manifest_annotations(None)), None)]
    #[tokio::test(flavor = "multi_thread")]
    async fn stream_schema_from_oci_launch_id_cases(
        #[case] manifest_annotations: Option<BTreeMap<String, String>>,
        #[case] expected_launch_id: Option<String>,
    ) {
        let mock_server = &MockServer::start().await;
        let image_reference = setup_mocks(
            mock_server,
            vec![schema_layer("test schema")],
            manifest_annotations,
        )
        .await;
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let results = stream_schema_from_oci(oci_config)
            .take(1)
            .collect::<Vec<_>>()
            .await;

        assert_eq!(results.len(), 1);
        match &results[0] {
            Ok(schema_state) => {
                assert_eq!(schema_state.sdl, "test schema");
                assert_eq!(schema_state.launch_id, expected_launch_id);
            }
            Err(e) => panic!("expected success, got error: {e}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_schema_from_oci_digest_unchanged_no_fetch() {
        let mock_server = &MockServer::start().await;
        let graph_id = "test-graph-id";
        let reference = "latest";
        let manifest_info = create_manifest_from_schema_layer("test schema", None);
        let blob_url = Url::parse(&format!(
            "{}/v2/{graph_id}/blobs/{}",
            mock_server.uri(),
            manifest_info.blob_digest
        ))
        .expect("url must be valid");

        // Track blob requests - should only be called once (on first poll)
        let blob_request_count = Arc::new(AtomicUsize::new(0));
        let blob_count = blob_request_count.clone();
        let schema_data = manifest_info.schema_data;
        Mock::given(method("GET"))
            .and(path(blob_url.path()))
            .respond_with(move |_request: &wiremock::Request| {
                blob_count.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(schema_data.clone())
            })
            .mount(mock_server)
            .await;

        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");

        // HEAD requests always return the same digest (unchanged)
        let _ = Mock::given(method("HEAD"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", &manifest_info.manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE),
            )
            .mount(mock_server)
            .await;

        // GET requests for manifest
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", &manifest_info.manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(serde_json::to_vec(&manifest_info.oci_manifest).unwrap()),
            )
            .mount(mock_server)
            .await;

        let image_reference = format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid");
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let mut stream = stream_schema_from_oci(oci_config);

        // first poll: digest is new, so schema should be fetched
        let first_result = stream.next().await;
        assert!(first_result.is_some());
        match first_result.unwrap() {
            Ok(schema_state) => {
                assert_eq!(schema_state.sdl, "test schema");
            }
            Err(e) => panic!("expected success, got error: {e}"),
        }
        assert_eq!(
            blob_request_count.load(Ordering::Relaxed),
            1,
            "Blob should be fetched once on first poll"
        );

        // second poll: digest is unchanged, so schema should not be fetched, wait for interval
        tokio::time::sleep(Duration::from_millis(50)).await;

        let timeout_result = timeout(Duration::from_millis(100), stream.next()).await;
        // should time out, it means no new result was produced since digest is unchanged
        assert!(
            timeout_result.is_err(),
            "Expected no new result when digest is unchanged"
        );
        assert_eq!(
            blob_request_count.load(Ordering::Relaxed),
            1,
            "Blob should not be fetched again when digest is unchanged"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_create_oci_schema_stream_tag_with_hot_reload() {
        let mock_server = &MockServer::start().await;
        let schema_layer = ImageLayer {
            data: "test schema".to_string().into(),
            media_type: APOLLO_SCHEMA_MEDIA_TYPE.to_string(),
            annotations: None,
        };
        let image_reference = setup_mocks(mock_server, vec![schema_layer], None).await;

        // Create OciConfig with tag reference and hot-reload enabled
        let oci_config = OciConfig {
            apollo_key: Some("test-api-key".to_string()),
            reference: image_reference.to_string(),
            hot_reload: true,
            poll_interval: Duration::from_millis(10),
            use_ssl: false,
            auth: RegistryAuthMode::Auto,
        };

        let result = create_oci_schema_stream(oci_config);
        assert!(result.is_ok(), "Tag with hot-reload should succeed");

        let mut stream = result.unwrap();
        let first_result = stream.next().await;
        assert!(
            first_result.is_some(),
            "Stream should yield at least one result"
        );
        match first_result.unwrap() {
            Ok(schema_state) => {
                assert_eq!(schema_state.sdl, "test schema");
            }
            Err(e) => panic!("Expected success, got error: {e}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_create_oci_schema_stream_tag_without_hot_reload() {
        let mock_server = &MockServer::start().await;
        let schema_layer = ImageLayer {
            data: "test schema".to_string().into(),
            media_type: APOLLO_SCHEMA_MEDIA_TYPE.to_string(),
            annotations: None,
        };
        let image_reference = setup_mocks(mock_server, vec![schema_layer], None).await;

        // Create OciConfig with tag reference and hot-reload disabled
        let oci_config = OciConfig {
            apollo_key: Some("test-api-key".to_string()),
            reference: image_reference.to_string(),
            hot_reload: false,
            poll_interval: Duration::from_millis(10),
            use_ssl: false,
            auth: RegistryAuthMode::Auto,
        };

        let result = create_oci_schema_stream(oci_config);
        assert!(result.is_err(), "Tag without hot-reload should fail");
        if let Err(e) = result {
            let error_msg = e.to_string();
            assert!(
                error_msg.contains("Tag references without --hot-reload are not yet supported."),
                "Error message should mention hot-reload requirement, got: {}",
                error_msg
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_create_oci_schema_stream_digest_with_hot_reload() {
        // Create a digest reference
        let digest_reference = "registry.example.com/repo@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

        // Create OciConfig with digest reference and hot-reload enabled
        let oci_config = OciConfig {
            apollo_key: Some("test-api-key".to_string()),
            reference: digest_reference.to_string(),
            hot_reload: true,
            poll_interval: Duration::from_millis(10),
            use_ssl: true,
            auth: RegistryAuthMode::Auto,
        };

        let result = create_oci_schema_stream(oci_config);
        assert!(result.is_err(), "Digest with hot-reload should fail");
        if let Err(e) = result {
            let error_msg = e.to_string();
            assert!(
                error_msg.contains(
                    "Digest references are immutable so --hot-reload flag is not allowed."
                ),
                "Error message should mention that hot-reload cannot be enabled for digests, got: {}",
                error_msg
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_create_oci_schema_stream_digest_without_hot_reload() {
        let mock_server = &MockServer::start().await;
        let schema_layer = ImageLayer {
            data: "test schema".to_string().into(),
            media_type: APOLLO_SCHEMA_MEDIA_TYPE.to_string(),
            annotations: None,
        };

        // Create manifest first to get the digest
        let oci_manifest = create_manifest_from_schema_layer("test schema", None);
        let manifest_digest = oci_manifest.manifest_digest.clone();

        // Set up mocks manually for digest reference
        let graph_id = "test-graph-id";
        let blob_digest = schema_layer.sha256_digest();
        let blob_url = Url::parse(&format!(
            "{}/v2/{graph_id}/blobs/{blob_digest}",
            mock_server.uri()
        ))
        .expect("url must be valid");

        Mock::given(method("GET"))
            .and(path(blob_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(schema_layer.data.clone()),
            )
            .mount(mock_server)
            .await;

        let manifest_digest_url = Url::parse(&format!(
            "{}/v2/{graph_id}/manifests/{}",
            mock_server.uri(),
            manifest_digest
        ))
        .expect("url must be valid");

        // Set up HEAD request for manifest digest
        Mock::given(method("HEAD"))
            .and(path(manifest_digest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", &manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE),
            )
            .mount(mock_server)
            .await;

        // Set up GET request for manifest digest
        Mock::given(method("GET"))
            .and(path(manifest_digest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", &manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                    .set_body_bytes(serde_json::to_vec(&oci_manifest.oci_manifest).unwrap()),
            )
            .mount(mock_server)
            .await;

        // Create digest reference
        let digest_ref = format!("{}/{graph_id}@{}", mock_server.address(), manifest_digest);

        // Create OciConfig with digest reference and hot-reload disabled
        let oci_config_digest = OciConfig {
            apollo_key: Some("test-api-key".to_string()),
            reference: digest_ref,
            hot_reload: false,
            poll_interval: Duration::from_millis(10),
            use_ssl: false,
            auth: RegistryAuthMode::Auto,
        };

        let result = create_oci_schema_stream(oci_config_digest);
        assert!(result.is_ok(), "Digest without hot-reload should succeed");

        let mut stream = result.unwrap();
        let first_result = stream.next().await;
        assert!(first_result.is_some(), "Stream should yield one result");
        match first_result.unwrap() {
            Ok(schema_state) => {
                assert_eq!(schema_state.sdl, "test schema");
            }
            Err(e) => panic!("Expected success, got error: {e}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_schema_from_oci_digest_changed_fetches() {
        let mock_server = &MockServer::start().await;
        let graph_id = "test-graph-id";
        let reference = "latest";
        let blob_request_count = Arc::new(AtomicUsize::new(0));

        let manifest_info1 = create_manifest_from_schema_layer("schema 1", None);
        let blob_url1 = Url::parse(&format!(
            "{}/v2/{graph_id}/blobs/{}",
            mock_server.uri(),
            manifest_info1.blob_digest
        ))
        .expect("url must be valid");

        let blob_count1 = blob_request_count.clone();
        Mock::given(method("GET"))
            .and(path(blob_url1.path()))
            .respond_with(move |_request: &Request| {
                blob_count1.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(manifest_info1.schema_data.clone())
            })
            .mount(mock_server)
            .await;

        let manifest_info2 = create_manifest_from_schema_layer("schema 2", None);
        let blob_url2 = Url::parse(&format!(
            "{}/v2/{graph_id}/blobs/{}",
            mock_server.uri(),
            manifest_info2.blob_digest
        ))
        .expect("url must be valid");
        let blob_count2 = blob_request_count.clone();
        Mock::given(method("GET"))
            .and(path(blob_url2.path()))
            .respond_with(move |_request: &Request| {
                blob_count2.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(manifest_info2.schema_data.clone())
            })
            .mount(mock_server)
            .await;

        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");

        // mock returns digest1, then digest2 sequentially
        // Stream loop: 2 HEAD requests (one per poll to check if digest changed)
        let _ = Mock::given(method("HEAD"))
            .and(path(manifest_url.path()))
            .respond_with(SequentialManifestDigests {
                digests: Mutex::new(VecDeque::from([
                    manifest_info1.manifest_digest.clone(),
                    manifest_info2.manifest_digest.clone(),
                ])),
            })
            .expect(2..=3)
            .mount(mock_server)
            .await;

        // mock requests for manifest1 then manifest2
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(SequentialManifests {
                manifests: Mutex::new(VecDeque::from([
                    (
                        manifest_info1.manifest_digest,
                        serde_json::to_vec(&manifest_info1.oci_manifest).unwrap(),
                    ),
                    (
                        manifest_info2.manifest_digest,
                        serde_json::to_vec(&manifest_info2.oci_manifest).unwrap(),
                    ),
                ])),
            })
            .expect(2..=3)
            .mount(mock_server)
            .await;

        let image_reference = format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid");
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let mut stream = stream_schema_from_oci(oci_config);

        // first poll: digest1 is new, so schema1 should be fetched
        let first_result = stream.next().await;
        assert!(first_result.is_some());
        match first_result.unwrap() {
            Ok(schema_state) => {
                assert_eq!(schema_state.sdl, "schema 1");
            }
            Err(e) => panic!("expected success, got error: {e}"),
        }

        // second poll: digest2 is different, so schema2 should be fetched
        let second_result = stream.next().await;
        assert!(second_result.is_some());
        match second_result.unwrap() {
            Ok(schema_state) => {
                assert_eq!(schema_state.sdl, "schema 2");
            }
            Err(e) => panic!("expected success, got error: {e}"),
        }
        assert_eq!(
            blob_request_count.load(Ordering::Relaxed),
            2,
            "Both blobs should be fetched when digest changes"
        );
    }

    struct SequentialBackoffResponse {
        responses: Mutex<VecDeque<ResponseTemplate>>,
    }

    impl Respond for SequentialBackoffResponse {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            self.responses
                .lock()
                .pop_front()
                .expect("should have enough responses")
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_schema_from_oci_backoff_error_retry() {
        let mock_server = &MockServer::start().await;
        let graph_id = "test-graph-id";
        let reference = "latest";

        let manifest_info = create_manifest_from_schema_layer("test schema", None);
        let blob_url = Url::parse(&format!(
            "{}/v2/{graph_id}/blobs/{}",
            mock_server.uri(),
            manifest_info.blob_digest
        ))
        .expect("url must be valid");

        Mock::given(method("GET"))
            .and(path(blob_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(manifest_info.schema_data.clone()),
            )
            .mount(mock_server)
            .await;

        let manifest_url = Url::parse(&format!(
            "{}/v2/{}/manifests/{}",
            mock_server.uri(),
            graph_id,
            reference
        ))
        .expect("url must be valid");

        // First GET request returns 429 with Retry-After header and OCI error envelope, second returns 200
        let oci_error_body = serde_json::json!({
            "errors": [{
                "code": "TOOMANYREQUESTS",
                "message": "pull request limit exceeded",
                "detail": {
                    "retryAfter": 10
                }
            }]
        });
        let _ = Mock::given(method("HEAD"))
            .and(path(manifest_url.path()))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Docker-Content-Digest", &manifest_info.manifest_digest)
                    .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE),
            )
            .expect(2)
            .mount(mock_server)
            .await;

        // GET request for manifest
        let _ = Mock::given(method("GET"))
            .and(path(manifest_url.path()))
            .respond_with(SequentialBackoffResponse {
                responses: Mutex::new(VecDeque::from([
                    // First response 429 to rate limit
                    ResponseTemplate::new(429)
                        .append_header("Retry-After", "10")
                        .append_header(http::header::CONTENT_TYPE, "application/json")
                        .set_body_json(&oci_error_body),
                    // Second response 200 to return the manifest
                    ResponseTemplate::new(200)
                        .append_header("Docker-Content-Digest", &manifest_info.manifest_digest)
                        .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                        .set_body_bytes(serde_json::to_vec(&manifest_info.oci_manifest).unwrap()),
                ])),
            })
            .mount(mock_server)
            .await;

        let image_reference = format!("{}/{graph_id}:{reference}", mock_server.address())
            .parse::<Reference>()
            .expect("url must be valid");
        let oci_config = OciConfig {
            apollo_key: Some("test-api-key".to_string()),
            reference: image_reference.to_string(),
            hot_reload: true,
            poll_interval: Duration::from_millis(10),
            use_ssl: false,
            auth: RegistryAuthMode::Auto,
        };

        let start_time = tokio::time::Instant::now();
        let mut stream = stream_schema_from_oci(oci_config);

        // The stream should eventually succeed after the backoff period
        // Use a timeout to ensure the test completes
        let result = timeout(Duration::from_secs(20), stream.next()).await;
        assert!(
            result.is_ok(),
            "Stream should produce an error first within timeout"
        );
        let first_result = result.unwrap();
        assert!(
            first_result.is_some() && first_result.as_ref().unwrap().is_err(),
            "First result should be an error"
        );

        let result = timeout(Duration::from_secs(20), stream.next()).await;
        assert!(
            result.is_ok(),
            "Stream should produce a result after the backoff period second within timeout"
        );

        let elapsed = start_time.elapsed();

        match result.unwrap() {
            Some(Ok(schema_state)) => {
                assert_eq!(schema_state.sdl, "test schema");
            }
            Some(Err(e)) => panic!("expected success after backoff retry, got error: {e}"),
            None => panic!("expected stream to yield a result"),
        }

        // Verify that at least 10 seconds elapsed (the retry_after_secs from Retry-After header)
        assert!(
            elapsed >= Duration::from_secs(10),
            "Should have slept for at least 10 seconds due to backoff, but elapsed time was {:?}",
            elapsed
        );
    }

    const CHUNK_ONE_JSON: &str = r#"{"format":"apollo-persisted-query-manifest","version":1,"operations":[{"id":"op-1","body":"query { one }"}]}"#;
    const CHUNK_TWO_JSON: &str = r#"{"format":"apollo-persisted-query-manifest","version":1,"operations":[{"id":"op-2","body":"query { two }"}]}"#;

    fn image_manifest_for_layers(
        layers: &[&ImageLayer],
        annotations: Option<BTreeMap<String, String>>,
    ) -> (String, Vec<u8>) {
        let descriptors = layers
            .iter()
            .map(|layer| OciDescriptor {
                media_type: layer.media_type.clone(),
                digest: layer.sha256_digest(),
                size: layer.data.len().try_into().unwrap(),
                urls: None,
                annotations: None,
                artifact_type: None,
            })
            .collect();
        let manifest = OciManifest::Image(OciImageManifest {
            schema_version: 2,
            media_type: Some(IMAGE_MANIFEST_MEDIA_TYPE.to_string()),
            config: Default::default(),
            layers: descriptors,
            subject: None,
            artifact_type: None,
            annotations,
        });
        let digest = calculate_manifest_digest(&manifest);
        let body = serde_json::to_vec(&manifest).unwrap();
        (digest, body)
    }

    /// Mount a blob GET that counts its fetches, returning the counter.
    async fn mount_counting_blob(mock_server: &MockServer, layer: &ImageLayer) -> Arc<AtomicUsize> {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        let data = layer.data.clone();
        Mock::given(method("GET"))
            .and(path(format!(
                "/v2/test-graph-id/blobs/{}",
                layer.sha256_digest()
            )))
            .respond_with(move |_request: &Request| {
                counter.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .append_header(http::header::CONTENT_TYPE, "application/octet-stream")
                    .set_body_bytes(data.clone())
            })
            .mount(mock_server)
            .await;
        count
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_pq_chunks_from_oci_success() {
        let mock_server = &MockServer::start().await;

        let image_reference = setup_mocks(
            mock_server,
            vec![
                pq_chunk_layer(CHUNK_ONE_JSON),
                pq_chunk_layer(CHUNK_TWO_JSON),
            ],
            None,
        )
        .await;
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let results = stream_pq_chunks_from_oci(oci_config)
            .take(1)
            .collect::<Vec<_>>()
            .await;

        assert_eq!(results.len(), 1);
        match &results[0] {
            // Chunks arrive in manifest layer order.
            Ok(chunks) => assert_eq!(
                chunks,
                &vec![CHUNK_ONE_JSON.to_string(), CHUNK_TWO_JSON.to_string()]
            ),
            Err(e) => panic!("expected success, got error: {e}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_pq_chunks_from_oci_emits_empty_set_without_chunk_layers() {
        let mock_server = &MockServer::start().await;

        // A zero-layer artifact is the build of an emptied list: it still emits (an empty set),
        // because the manifest poller blocks startup on the first emission, and in enforcing
        // mode that empty manifest deliberately blocks all traffic. An absent tag (no list
        // linked) is a fetch error instead, so the two stay distinguishable.
        let image_reference = setup_mocks(mock_server, vec![], None).await;
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let results = stream_pq_chunks_from_oci(oci_config)
            .take(1)
            .collect::<Vec<_>>()
            .await;

        assert_eq!(results.len(), 1);
        match &results[0] {
            Ok(chunks) => assert!(chunks.is_empty()),
            Err(e) => panic!("expected success, got error: {e}"),
        }
    }

    /// Mount HEAD/GET manifest mocks whose response is read from the returned shared slot, so a
    /// test can move the tag by replacing the slot's (digest, body).
    async fn mount_switchable_manifest(
        mock_server: &MockServer,
        initial: (String, Vec<u8>),
    ) -> Arc<Mutex<(String, Vec<u8>)>> {
        let current_manifest = Arc::new(Mutex::new(initial));
        let manifest_path = "/v2/test-graph-id/manifests/latest";
        {
            let current = current_manifest.clone();
            Mock::given(method("HEAD"))
                .and(path(manifest_path))
                .respond_with(move |_request: &Request| {
                    let (digest, _) = current.lock().clone();
                    ResponseTemplate::new(200)
                        .append_header("Docker-Content-Digest", digest)
                        .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                })
                .mount(mock_server)
                .await;
        }
        {
            let current = current_manifest.clone();
            Mock::given(method("GET"))
                .and(path(manifest_path))
                .respond_with(move |_request: &Request| {
                    let (digest, body) = current.lock().clone();
                    ResponseTemplate::new(200)
                        .append_header("Docker-Content-Digest", digest)
                        .append_header(http::header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)
                        .set_body_bytes(body)
                })
                .mount(mock_server)
                .await;
        }
        current_manifest
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_pq_chunks_caches_chunks_and_skips_chunk_identical_publishes() {
        let mock_server = &MockServer::start().await;

        let chunk_one = pq_chunk_layer(CHUNK_ONE_JSON);
        let chunk_two = pq_chunk_layer(CHUNK_TWO_JSON);

        let v1 = image_manifest_for_layers(&[&chunk_one], None);
        // The manifest digest moves (annotation-only change, like a pointer re-tag carrying a
        // new ordering ID) but the chunk layers are identical.
        let v2 = image_manifest_for_layers(
            &[&chunk_one],
            Some(BTreeMap::from([(
                "com.example.note".to_string(),
                "annotation only".to_string(),
            )])),
        );
        // A persisted query publish adds a chunk.
        let v3 = image_manifest_for_layers(&[&chunk_one, &chunk_two], None);

        let chunk_one_fetches = mount_counting_blob(mock_server, &chunk_one).await;
        let chunk_two_fetches = mount_counting_blob(mock_server, &chunk_two).await;

        let current_manifest = mount_switchable_manifest(mock_server, v1).await;

        let oci_config = mock_oci_config_with_reference(format!(
            "{}/test-graph-id:latest",
            mock_server.address()
        ));
        let mut stream = Box::pin(stream_pq_chunks_from_oci(oci_config));

        let first = timeout(Duration::from_secs(30), stream.next())
            .await
            .expect("first emission should arrive")
            .expect("stream should not end")
            .expect("first emission should succeed");
        assert_eq!(first, vec![CHUNK_ONE_JSON.to_string()]);
        assert_eq!(chunk_one_fetches.load(Ordering::SeqCst), 1);

        // Move the tag to the chunk-identical publish: no emission, and the unchanged chunk is
        // not refetched. 200ms covers ~20 polls at the 10ms test interval.
        *current_manifest.lock() = v2;
        let nothing = timeout(Duration::from_millis(200), stream.next()).await;
        assert!(
            nothing.is_err(),
            "a publish with identical chunk layers must not emit a persisted query update"
        );
        assert_eq!(chunk_one_fetches.load(Ordering::SeqCst), 1);

        // Move the tag to the publish that adds a chunk: one emission with both chunks in layer
        // order, fetching only the new blob.
        *current_manifest.lock() = v3;
        let second = timeout(Duration::from_secs(30), stream.next())
            .await
            .expect("second emission should arrive")
            .expect("stream should not end")
            .expect("second emission should succeed");
        assert_eq!(
            second,
            vec![CHUNK_ONE_JSON.to_string(), CHUNK_TWO_JSON.to_string()]
        );
        assert_eq!(chunk_one_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(chunk_two_fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_pq_chunks_bad_gzip_emits_error() {
        let mock_server = &MockServer::start().await;

        let corrupt_chunk = ImageLayer {
            data: b"not gzip data".to_vec().into(),
            media_type: APOLLO_PERSISTED_QUERY_CHUNK_MEDIA_TYPE.to_string(),
            annotations: None,
        };
        let image_reference = setup_mocks(mock_server, vec![corrupt_chunk], None).await;
        let oci_config = mock_oci_config_with_reference(image_reference.to_string());

        let results = stream_pq_chunks_from_oci(oci_config)
            .take(1)
            .collect::<Vec<_>>()
            .await;

        assert_eq!(results.len(), 1);
        assert!(
            matches!(&results[0], Err(OciError::ChunkDecompress(_))),
            "expected a chunk decompression error, got {:?}",
            results[0].as_ref().map(|chunks| chunks.len())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_oci_pq_chunk_stream_follows_tag_regardless_of_hot_reload() {
        for hot_reload in [false, true] {
            let oci_config = OciConfig {
                hot_reload,
                ..mock_oci_config_with_reference(
                    "registry.example.com/test-graph:latest".to_string(),
                )
            };
            assert!(
                create_oci_pq_chunk_stream(oci_config).is_ok(),
                "a tag reference must be accepted with hot_reload={hot_reload}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_oci_pq_chunk_stream_fetches_digest_once_regardless_of_hot_reload() {
        for hot_reload in [false, true] {
            let oci_config = OciConfig {
                hot_reload,
                ..mock_oci_config_with_reference(format!(
                    "registry.example.com/test-graph@sha256:{}",
                    "a".repeat(64)
                ))
            };
            let stream = create_oci_pq_chunk_stream(oci_config).unwrap_or_else(|e| {
                panic!("a digest reference must be accepted with hot_reload={hot_reload}: {e}")
            });
            // One fetch, then the stream ends: nothing polls an immutable reference. The fetch
            // itself fails here (no registry behind the mock config), which is fine.
            let results = stream.collect::<Vec<_>>().await;
            assert_eq!(results.len(), 1, "hot_reload={hot_reload}");
            assert!(results[0].is_err(), "hot_reload={hot_reload}");
        }
    }
}
