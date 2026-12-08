use std::time::Duration;

use crate::plugins::traffic_shaping::Http2Config;

/// Default for idle keep-alive sockets in a connection pool for HttpClientService
///
/// NOTE: the default in hyper is 90s but historically has been set much lower (5s). I couldn't
/// find a reason for such a low timeout for keep-alive sockets, so bumping it to 15s;
/// taste/adjust, but leave a comment giving justification for any new threshold
const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Default timeout for HTTP/2 keep-alive pings in HttpClientService
///
/// NOTE: hyper_util's default keep-alive timeout is 20s, so we use the same value here
pub(crate) const DEFAULT_HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Default maximum age for a pooled connection in HttpClientService
///
/// Bounds how long a DNS change (a GSLB failover, say) takes to reach a busy connection: about
/// this long, plus the record's TTL. One reconnect per pooled connection every few minutes is
/// cheap; never reconnecting is how routers end up pinned to a datacenter that has been drained.
const DEFAULT_CONNECTION_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// HTTP client configuration
#[apollo_configuration::configuration]
#[derive(PartialEq)]
pub(crate) struct HttpClientConfig {
    /// Whether to use HTTP/2 for coprocessor requests: `enable`, `disable` (default) or `http2only`.
    #[config(default)]
    pub(crate) http2: Http2Config,

    /// Specify a DNS resolution strategy to use when resolving the coprocessor URL.
    pub(crate) dns_resolution_strategy: Option<DnsResolutionStrategy>,

    #[serde(deserialize_with = "humantime_serde::deserialize")]
    #[schemars(with = "Option<String>", transform = without_default)]
    /// Specify a timeout for idle sockets being kept-alive in the client's connection pool.
    /// Defaults to 15 seconds; `null` disables idle eviction.
    // std Duration has no Validate impl, but the type guarantees validity.
    #[config(default = default_pool_idle_timeout(), skip_validate)]
    pub(crate) pool_idle_timeout: Option<Duration>,

    /// Configure the interval for HTTP/2 keep-alive pings. Requires HTTP/2 to be enabled. If
    /// unset (the default), keep-alive pings are disabled.
    #[serde(deserialize_with = "humantime_serde::deserialize")]
    #[schemars(with = "Option<String>", default)]
    // std Duration has no Validate impl, but the type guarantees validity.
    #[config(skip_validate)]
    pub(crate) experimental_http2_keep_alive_interval: Option<Duration>,

    /// Configure the timeout for HTTP/2 keep-alive pings. Requires HTTP/2 to be enabled and
    /// `experimental_http2_keep_alive_interval` to be set. Defaults to 20 seconds.
    // NB: can't make this non-optional due to the builder, but this gets
    // `unwrap_or(DEFAULT_HTTP2_KEEP_ALIVE_TIMEOUT)`'ed at the callsite.
    #[serde(deserialize_with = "humantime_serde::deserialize")]
    #[schemars(with = "Option<String>", default)]
    // std Duration has no Validate impl, but the type guarantees validity.
    #[config(skip_validate)]
    pub(crate) experimental_http2_keep_alive_timeout: Option<Duration>,

    /// Stop reusing a pooled connection once it is this old. Requests already in flight on it
    /// finish; the next request opens a new connection, which resolves DNS again. Each
    /// connection's limit is jittered down by up to 20%. Defaults to 5 minutes; must be greater
    /// than zero; `null` turns it off.
    #[serde(deserialize_with = "humantime_serde::deserialize")]
    #[schemars(with = "Option<String>", transform = without_default)]
    #[config(default = default_connection_max_age(), validate = validate_connection_max_age)]
    pub(crate) connection_max_age: Option<Duration>,
}

#[cfg(any(test, feature = "snapshot"))]
#[buildstructor::buildstructor]
impl HttpClientConfig {
    /// An omitted or `None` `pool_idle_timeout` or `connection_max_age` gets its default,
    /// including through `and_pool_idle_timeout(None)`. To turn either off, use struct
    /// initialization syntax with that field set to `None`.
    #[builder]
    pub(crate) fn new(
        http2: Option<Http2Config>,
        dns_resolution_strategy: Option<DnsResolutionStrategy>,
        pool_idle_timeout: Option<Duration>,
        experimental_http2_keep_alive_interval: Option<Duration>,
        experimental_http2_keep_alive_timeout: Option<Duration>,
        connection_max_age: Option<Duration>,
    ) -> Self {
        Self {
            http2: http2.unwrap_or_default(),
            dns_resolution_strategy,
            pool_idle_timeout: pool_idle_timeout.or_else(default_pool_idle_timeout),
            experimental_http2_keep_alive_interval,
            experimental_http2_keep_alive_timeout,
            connection_max_age: connection_max_age.or_else(default_connection_max_age),
        }
    }
}

/// Removes a field's schema `default`, for `pool_idle_timeout` fields whose generated default
/// would be misleading: a `{secs, nanos}` object, or `null`, which means "disable".
pub(crate) fn without_default(schema: &mut schemars::Schema) {
    schema.remove("default");
}

/// The default for `connection_max_age`, wherever a client's config leaves it out.
pub(crate) fn default_connection_max_age() -> Option<Duration> {
    Some(DEFAULT_CONNECTION_MAX_AGE)
}

/// Zero would retire every connection after one request; `null` is the way to turn the limit off.
pub(crate) fn validate_connection_max_age(
    connection_max_age: &Option<Duration>,
    mut errors: apollo_configuration::ErrorCollector<'_>,
) {
    if connection_max_age.is_some_and(|max_age| max_age.is_zero()) {
        errors.report_simple("connection_max_age must be greater than zero; use `null` to disable");
    }
}

/// Returns the hardcoded default pool idle timeout for keep-alive sockets in a client's connection
/// pool. Useful as a default for serde deserializers or other areas where this default is needed
pub(crate) fn default_pool_idle_timeout() -> Option<Duration> {
    Some(DEFAULT_POOL_IDLE_TIMEOUT)
}

#[apollo_configuration::configuration]
#[derive(PartialEq, Eq, Hash, Copy)]
pub(crate) enum DnsResolutionStrategy {
    /// Only query for `A` (IPv4) records
    Ipv4Only,
    /// Only query for `AAAA` (IPv6) records
    Ipv6Only,
    /// Query for both `A` (IPv4) and `AAAA` (IPv6) records in parallel
    Ipv4AndIpv6,
    /// Query for `AAAA` (IPv6) records first; if that fails, query for `A` (IPv4) records
    Ipv6ThenIpv4,
    #[config(default)]
    /// Default: Query for `A` (IPv4) records first; if that fails, query for `AAAA` (IPv6) records
    Ipv4ThenIpv6,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::humantime_seconds("pool_idle_timeout: 30s", Some(Duration::from_secs(30)))]
    #[case::humantime_millis("pool_idle_timeout: 500ms", Some(Duration::from_millis(500)))]
    #[case::humantime_minutes("pool_idle_timeout: 2m", Some(Duration::from_secs(120)))]
    #[case::explicit_null("pool_idle_timeout: null", None)]
    fn test_pool_idle_timeout_deserialization(
        #[case] yaml: &str,
        #[case] expected: Option<Duration>,
    ) {
        let client: HttpClientConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(client.pool_idle_timeout, expected);
    }

    #[test]
    fn test_pool_idle_timeout_default_when_omitted() {
        let client: HttpClientConfig = yaml_serde::from_str("{}").unwrap();
        assert_eq!(client.pool_idle_timeout, Some(DEFAULT_POOL_IDLE_TIMEOUT));
    }

    #[test]
    fn test_pool_idle_timeout_default_value() {
        assert_eq!(DEFAULT_POOL_IDLE_TIMEOUT, Duration::from_secs(15));
        assert_eq!(default_pool_idle_timeout(), Some(Duration::from_secs(15)));
    }

    #[test]
    fn test_client_default_has_pool_idle_timeout() {
        let client = HttpClientConfig::default();
        assert_eq!(client.pool_idle_timeout, Some(DEFAULT_POOL_IDLE_TIMEOUT));
        assert_eq!(
            client,
            yaml_serde::from_str::<HttpClientConfig>("{}").unwrap()
        );
        assert_eq!(client, HttpClientConfig::builder().build());
    }

    #[test]
    fn test_http2_default_when_omitted() {
        let client: HttpClientConfig = yaml_serde::from_str("{}").unwrap();
        assert_eq!(client.http2, Http2Config::Disable);
    }

    #[test]
    fn test_client_deny_unknown_fields() {
        let result: Result<HttpClientConfig, _> = yaml_serde::from_str("bogus_field: true");
        assert!(result.is_err());
    }

    #[rstest]
    #[case::humantime_seconds(
        "experimental_http2_keep_alive_interval: 30s",
        Some(Duration::from_secs(30))
    )]
    #[case::humantime_millis(
        "experimental_http2_keep_alive_interval: 500ms",
        Some(Duration::from_millis(500))
    )]
    #[case::explicit_null("experimental_http2_keep_alive_interval: null", None)]
    #[case::omitted("{}", None)]
    fn test_keep_alive_interval_deserialization(
        #[case] yaml: &str,
        #[case] expected: Option<Duration>,
    ) {
        let client: HttpClientConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(client.experimental_http2_keep_alive_interval, expected);
    }

    #[rstest]
    #[case::minutes("connection_max_age: 1m", Some(Duration::from_secs(60)))]
    #[case::explicit_null("connection_max_age: null", None)]
    #[case::omitted("{}", Some(Duration::from_secs(300)))]
    fn connection_max_age_deserializes(#[case] yaml: &str, #[case] expected: Option<Duration>) {
        let client: HttpClientConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(client.connection_max_age, expected);
    }

    #[rstest]
    #[case::humantime_seconds(
        "experimental_http2_keep_alive_timeout: 10s",
        Some(Duration::from_secs(10))
    )]
    #[case::humantime_millis(
        "experimental_http2_keep_alive_timeout: 500ms",
        Some(Duration::from_millis(500))
    )]
    #[case::explicit_null("experimental_http2_keep_alive_timeout: null", None)]
    #[case::omitted("{}", None)]
    fn test_keep_alive_timeout_deserialization(
        #[case] yaml: &str,
        #[case] expected: Option<Duration>,
    ) {
        let client: HttpClientConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(client.experimental_http2_keep_alive_timeout, expected);
    }
}
