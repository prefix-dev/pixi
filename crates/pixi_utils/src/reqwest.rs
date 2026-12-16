use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use pixi_auth::{get_auth_middleware, get_auth_store};
use pixi_config::Config;
use pixi_consts::consts;
use rattler_networking::{
    AuthChallengeMiddleware, AuthenticationStorageError, GCSMiddleware, LazyClient,
    MirrorMiddleware, OciMiddleware, OfflineMiddleware, S3Middleware, mirror_middleware::Mirror,
};
use reqwest::Client;
use reqwest_middleware::{ClientWithMiddleware, Middleware};
use reqwest_retry::RetryTransientMiddleware;
use retry_policies::policies::ExponentialBackoff;

use itertools::Itertools;
use serde::Serialize;

use crate::tls::CertEnvSource;
#[cfg(any(feature = "native-tls", feature = "rustls"))]
use crate::tls::Certificates;

/// An error that occurs when building pixi's HTTP clients.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum ReqwestClientError {
    #[error("failed to load the authentication storage")]
    AuthStorage(#[from] AuthenticationStorageError),

    #[error("failed to configure the proxies from the pixi config")]
    Proxy(#[source] reqwest::Error),

    #[error("mirror URL '{mirror}' overlaps with URL '{endpoint}' of PyPI proxy index {proxy}")]
    #[diagnostic(help("remove the overlapping entry from [mirrors] or pypi-config.proxy-index"))]
    ProxyIndexConflict {
        mirror: String,
        endpoint: String,
        proxy: String,
    },
}

/// The default retry policy employed by pixi.
/// TODO: At some point we might want to make this configurable.
pub fn default_retry_policy() -> ExponentialBackoff {
    ExponentialBackoff::builder().build_with_max_retries(3)
}

pub fn mirror_middleware(config: &Config) -> MirrorMiddleware {
    let mut internal_map = HashMap::new();
    tracing::debug!("Using mirrors: {:?}", config.mirror_map());

    fn ensure_trailing_slash(url: &url::Url) -> url::Url {
        if url.path().ends_with('/') {
            url.clone()
        } else {
            // Do not use `join` because it removes the last element
            format!("{url}/")
                .parse()
                .expect("Failed to add trailing slash to URL")
        }
    }

    for (key, value) in config.mirror_map() {
        let mut mirrors = Vec::new();
        for v in value {
            mirrors.push(Mirror {
                url: ensure_trailing_slash(v),
                no_bz2: false,
                no_zstd: false,
                max_failures: None,
            });
        }
        internal_map.insert(ensure_trailing_slash(key), mirrors);
    }

    MirrorMiddleware::from_map(internal_map)
}

/// Creates OCI middleware using pixi's authentication store.
pub fn oci_middleware(
    client: LazyReqwestClient,
    config: &Config,
) -> Result<OciMiddleware, ReqwestClientError> {
    let client = LazyClient::new(|| ClientWithMiddleware::new(client.into_client(), vec![]));
    let auth_store = get_auth_store(config)?;

    Ok(OciMiddleware::new(client).with_authentication_storage(auth_store))
}

static DEFAULT_REQWEST_USER_AGENT: LazyLock<String> =
    LazyLock::new(|| format!("pixi/{}", consts::PIXI_VERSION));
static DEFAULT_REQWEST_TIMEOUT_SEC: Duration = Duration::from_secs(5 * 60);
static DEFAULT_REQWEST_IDLE_PER_HOST: usize = 20;

/// The default `TlsRootCerts` mode for the active TLS backend.
///
/// On `native-tls` builds pixi's own client always talks to the OS trust store,
/// so the default mirrors that with `System`. On `rustls` builds the
/// bundled Mozilla roots are portable and work without any platform integration,
/// so the default is `Webpki`. Users can still override explicitly via
/// `tls-root-certs` in their config.
pub const fn default_tls_root_certs() -> pixi_config::TlsRootCerts {
    #[cfg(feature = "native-tls")]
    {
        pixi_config::TlsRootCerts::System
    }
    #[cfg(not(feature = "native-tls"))]
    {
        pixi_config::TlsRootCerts::Webpki
    }
}

/// Resolve the effective `TlsRootCerts` mode for a given config.
///
/// Falls back to [`default_tls_root_certs`] when the user has not set the field.
fn resolve_tls_root_certs(config: Option<&Config>) -> pixi_config::TlsRootCerts {
    config
        .and_then(Config::tls_root_certs)
        .unwrap_or_else(default_tls_root_certs)
}

/// Whether uv's reqwest client should load the platform's system root certificates.
///
/// uv 0.11 only supports rustls and exposes a single `with_system_certs(bool)` knob:
/// `true` -> let rustls-platform-verifier / `SSL_CERT_FILE`/`SSL_CERT_DIR` provide trust,
/// `false` -> fall back to the bundled Mozilla webpki roots.
///
/// Mirrors pixi's resolved [`pixi_config::TlsRootCerts`]: only `System`
/// (and the deprecated `LegacyNative` alias) maps to `true`. The deprecated
/// `All` mode falls through to `false`; see `load_root_certificates` for the
/// runtime warning.
#[allow(deprecated)]
pub fn should_use_system_certs_for_uv(config: &Config) -> bool {
    matches!(
        resolve_tls_root_certs(Some(config)),
        pixi_config::TlsRootCerts::System | pixi_config::TlsRootCerts::LegacyNative
    )
}

/// Returns the name of the TLS backend used by this build.
///
/// This is determined at compile time based on the enabled features.
pub fn tls_backend() -> &'static str {
    #[cfg(feature = "native-tls")]
    {
        "native-tls"
    }

    #[cfg(not(feature = "native-tls"))]
    {
        "rustls"
    }
}

/// The root certificates pixi's HTTP client trusts, taking the TLS backend
/// default, the `tls-root-certs` setting and `SSL_CERT_FILE` / `SSL_CERT_DIR`
/// into account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectiveTlsRootCerts {
    /// The root store selected by `tls-root-certs`, or the backend default.
    pub mode: pixi_config::TlsRootCerts,
    /// Whether `mode` is the backend default because `tls-root-certs` is unset.
    pub is_default: bool,
    /// The environment variables whose certificates are in use.
    pub env_sources: Vec<CertEnvSource>,
    /// Whether the environment certificates replace the roots of `mode`
    /// (rustls) instead of being added to them (native-tls).
    pub env_replaces_mode: bool,
}

impl std::fmt::Display for EffectiveTlsRootCerts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env = self
            .env_sources
            .iter()
            .map(|source| format!("{}={}", source.variable, source.value))
            .join(", ");
        if self.env_sources.is_empty() {
            write!(f, "{}", self.mode)?;
            if self.is_default {
                write!(f, " (default)")?;
            }
            Ok(())
        } else if self.env_replaces_mode {
            write!(f, "{env} (overrides {})", self.mode)
        } else {
            write!(f, "{} + {env}", self.mode)
        }
    }
}

/// Resolve which root certificates pixi's HTTP client trusts for the
/// `configured` `tls-root-certs` value, or for the backend default when it is
/// `None`, given the environment certificates from
/// [`Certificates::env_sources`].
///
/// Follows the same rules as [`reqwest_client_builder`]. The deprecated
/// `native` and `all` modes are reported as `system`, which is how they behave.
#[allow(deprecated)]
pub fn effective_tls_root_certs(
    configured: Option<pixi_config::TlsRootCerts>,
    env_sources: Vec<CertEnvSource>,
) -> EffectiveTlsRootCerts {
    let mode = match configured.unwrap_or_else(default_tls_root_certs) {
        pixi_config::TlsRootCerts::Webpki => pixi_config::TlsRootCerts::Webpki,
        pixi_config::TlsRootCerts::System
        | pixi_config::TlsRootCerts::LegacyNative
        | pixi_config::TlsRootCerts::All => pixi_config::TlsRootCerts::System,
    };
    EffectiveTlsRootCerts {
        mode,
        is_default: configured.is_none(),
        env_sources,
        env_replaces_mode: cfg!(not(feature = "native-tls")),
    }
}

#[cfg(feature = "rustls")]
#[allow(deprecated)]
fn rustls_certificates_for_mode(
    mode: pixi_config::TlsRootCerts,
    env_certs: Option<Certificates>,
) -> Option<Certificates> {
    match mode {
        pixi_config::TlsRootCerts::Webpki => {
            Some(env_certs.unwrap_or_else(Certificates::webpki_roots))
        }
        pixi_config::TlsRootCerts::System
        | pixi_config::TlsRootCerts::LegacyNative
        | pixi_config::TlsRootCerts::All => env_certs,
    }
}

pub fn reqwest_client_builder(
    config: Option<&Config>,
) -> Result<reqwest::ClientBuilder, ReqwestClientError> {
    #[cfg_attr(
        not(any(feature = "native-tls", feature = "rustls")),
        allow(unused_mut)
    )]
    let mut builder = base_client_builder(config)?;

    #[cfg_attr(
        not(any(feature = "native-tls", feature = "rustls")),
        allow(unused_variables)
    )]
    let tls_root_certs = resolve_tls_root_certs(config);

    // Let reqwest's rustls backend use rustls-platform-verifier for System
    // mode. Explicit roots disable that verifier, so only configure them for
    // Webpki mode or when SSL_CERT_FILE / SSL_CERT_DIR override the mode.
    #[cfg(feature = "native-tls")]
    {
        builder = builder.use_native_tls();
        builder = apply_native_tls_roots(builder, tls_root_certs);
    }
    #[cfg(feature = "rustls")]
    {
        builder = builder.use_rustls_tls();
        if let Some(certs) = rustls_certificates_for_mode(tls_root_certs, Certificates::from_env())
        {
            builder = builder.tls_certs_only(certs.to_reqwest_certs());
        }
    }

    Ok(builder)
}

/// The client settings that don't depend on the TLS root certificates.
fn base_client_builder(
    config: Option<&Config>,
) -> Result<reqwest::ClientBuilder, ReqwestClientError> {
    let mut builder = Client::builder()
        .pool_max_idle_per_host(DEFAULT_REQWEST_IDLE_PER_HOST)
        .user_agent(DEFAULT_REQWEST_USER_AGENT.as_str())
        .read_timeout(DEFAULT_REQWEST_TIMEOUT_SEC);

    let proxies = config
        .map(|c| c.get_proxies())
        .transpose()
        .map_err(ReqwestClientError::Proxy)?
        .unwrap_or_default();

    for p in proxies {
        builder = builder.proxy(p);
    }

    Ok(builder)
}

/// Configure root certificates for the native-tls backend.
///
/// System keeps the OS store and merges any `SSL_CERT_FILE`/`SSL_CERT_DIR`
/// roots. Webpki replaces the OS store with the bundled Mozilla roots.
#[cfg(feature = "native-tls")]
#[allow(deprecated)]
fn apply_native_tls_roots(
    mut builder: reqwest::ClientBuilder,
    mode: pixi_config::TlsRootCerts,
) -> reqwest::ClientBuilder {
    match mode {
        pixi_config::TlsRootCerts::Webpki => {
            let mut certs = Certificates::webpki_roots();
            if let Some(env_certs) = Certificates::from_env() {
                certs.merge(env_certs);
            }
            builder.tls_certs_only(certs.to_reqwest_certs())
        }
        pixi_config::TlsRootCerts::System
        | pixi_config::TlsRootCerts::LegacyNative
        | pixi_config::TlsRootCerts::All => {
            if let Some(env_certs) = Certificates::from_env() {
                for cert in env_certs.to_reqwest_certs() {
                    builder = builder.add_root_certificate(cert);
                }
            }
            builder
        }
    }
}

pub fn build_reqwest_middleware_stack(
    config: &Config,
    client: &LazyReqwestClient,
    s3_config_project: Option<HashMap<String, rattler_networking::s3_middleware::S3Config>>,
) -> Result<Box<[Arc<dyn Middleware>]>, ReqwestClientError> {
    let mut result: Vec<Arc<dyn Middleware>> = Vec::new();

    // The offline middleware must be the very first middleware in the stack so
    // that in offline mode every request is rejected before any other
    // middleware (retry, mirror rewriting, authentication) can run, let alone
    // reach the network.
    if config.offline() {
        result.push(Arc::new(OfflineMiddleware));
    }

    // Retry middleware must come before mirror middleware so that when a mirror
    // returns a server error (e.g. 500), the retry will go through the mirror
    // middleware again, which will then select a different mirror due to the
    // recorded failure.
    result.push(Arc::new(RetryTransientMiddleware::new_with_policy(
        default_retry_policy(),
    )));

    // The mirror middleware is only needed when mirrors are configured.
    if !config.mirror_map().is_empty() {
        result.push(Arc::new(mirror_middleware(config)));
    }

    // The OCI middleware rewrites `oci://` requests into real registry requests
    // and is a no-op for other URL schemes. It must be installed unconditionally
    // so that `oci://` channels work even without a mirror configured.
    result.push(Arc::new(oci_middleware(client.clone(), config)?));

    result.push(Arc::new(GCSMiddleware::default()));

    let s3_config_global = config.compute_s3_config();
    let s3_config_project = s3_config_project.unwrap_or_default();
    let mut s3_config = HashMap::new();
    s3_config.extend(s3_config_global);
    s3_config.extend(s3_config_project);

    let store = get_auth_store(config)?;
    result.push(Arc::new(S3Middleware::new(s3_config, store)));

    result.push(Arc::new(get_auth_middleware(config)?));

    // Reacts to `WWW-Authenticate` challenges
    let config = config.clone();
    let flow = rattler_networking::trusted_publishing::PrefixAuthAmbientFlow::with_lazy_client(
        rattler_networking::LazyClient::new_fallible(move || {
            configured_client_builder(&config)
                .map_err(rattler_networking::AuthFlowError::new)?
                .build()
                .map(ClientWithMiddleware::from)
                .map_err(rattler_networking::AuthFlowError::new)
        }),
    );
    result.push(Arc::new(AuthChallengeMiddleware::new(vec![Arc::new(flow)])));

    Ok(result.into_boxed_slice())
}

pub fn build_reqwest_clients(
    config: Option<&Config>,
    s3_config_project: Option<HashMap<String, rattler_networking::s3_middleware::S3Config>>,
) -> Result<(Client, ClientWithMiddleware), ReqwestClientError> {
    // If we do not have a config, we will just load the global default.
    let config = if let Some(config) = config {
        Cow::Borrowed(config)
    } else {
        Cow::Owned(Config::load_global())
    };

    let lazy_client = LazyReqwestClient::new(&config)?;
    let middleware = build_reqwest_middleware_stack(&config, &lazy_client, s3_config_project)?;

    let client = lazy_client.into_client();
    let authenticated_client = ClientWithMiddleware::new(client.clone(), middleware);

    Ok((client, authenticated_client))
}

pub fn build_lazy_reqwest_clients(
    config: Option<&Config>,
    s3_config_project: Option<HashMap<String, rattler_networking::s3_middleware::S3Config>>,
) -> Result<(LazyReqwestClient, LazyClient), ReqwestClientError> {
    // If we do not have a config, we will just load the global default.
    let config = if let Some(config) = config {
        Cow::Borrowed(config)
    } else {
        Cow::Owned(Config::load_global())
    };

    let client = LazyReqwestClient::new(&config)?;
    let middleware_stack = build_reqwest_middleware_stack(&config, &client, s3_config_project)?;

    let client_for_middleware = client.clone();
    let client_with_middleware = rattler_networking::LazyClient::new(move || {
        let client = client_for_middleware.into_client();
        ClientWithMiddleware::new(client, middleware_stack)
    });

    Ok((client, client_with_middleware))
}

/// This is a wrapper around reqwest::Client that initializes the client lazily.
///
/// This is useful because the initialization of the client can be expensive.
#[derive(Clone)]
pub struct LazyReqwestClient {
    pub client: Arc<LazyLock<reqwest::Client, Box<dyn FnOnce() -> reqwest::Client + Send + Sync>>>,
}

fn configured_client_builder(
    config: &Config,
) -> Result<reqwest::ClientBuilder, ReqwestClientError> {
    Ok(reqwest_client_builder(Some(config))?.danger_accept_invalid_certs(config.tls_no_verify()))
}

impl LazyReqwestClient {
    pub fn new(config: &Config) -> Result<Self, ReqwestClientError> {
        let tls_no_verify = config.tls_no_verify();
        if tls_no_verify {
            tracing::warn!(
                "TLS verification is disabled. This is insecure and should only be used for testing or internal networks."
            );
        }

        let builder = configured_client_builder(config)?;
        // The rustls platform verifier fails to build when the system has no
        // root certificates. Fall back to trusting no roots, so HTTPS requests
        // fail certificate verification instead of pixi aborting.
        let builder_without_roots = base_client_builder(Some(config))?
            .tls_certs_only(std::iter::empty::<reqwest::Certificate>())
            .danger_accept_invalid_certs(tls_no_verify);

        Ok(Self {
            client: Arc::new(LazyLock::new(Box::new(move || {
                let start = Instant::now();
                let client = builder.build().unwrap_or_else(|err| {
                    // reqwest's own message is only "builder error".
                    let reason = std::error::Error::source(&err)
                        .map_or_else(|| err.to_string(), ToString::to_string);
                    tracing::error!(
                        "failed to load the TLS root certificates, HTTPS requests will fail: {reason}"
                    );
                    builder_without_roots
                        .build()
                        .expect("failed to create reqwest Client")
                });
                tracing::debug!("instantiating reqwest Client took {:?}", start.elapsed());
                client
            }))),
        })
    }

    pub fn into_client(self) -> reqwest::Client {
        (*self.client).clone()
    }
}

/// A mirror prefix can cover an entire host, an index, or a subtree of its files.
fn prefixes_overlap(left: &url::Url, right: &url::Url) -> bool {
    fn contains(base: &str, path: &str) -> bool {
        path.strip_prefix(base.trim_end_matches('/'))
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
    }

    left.scheme() == right.scheme()
        && left.host() == right.host()
        && left.port() == right.port()
        && (contains(left.path(), right.path()) || contains(right.path(), left.path()))
}

/// Reject overlapping rewrites on both sides of uv's proxy route.
fn check_proxy_index_mirrors(config: &Config) -> Result<(), ReqwestClientError> {
    // uv supplies this prefix internally for PyPI, even when omitted in config.toml.
    static PYPI_FILES: LazyLock<url::Url> = LazyLock::new(|| {
        url::Url::parse("https://files.pythonhosted.org/packages/").expect("valid PyPI URL")
    });

    for (position, proxy) in config.pypi_config.proxy_index.iter().enumerate() {
        let upstream = &proxy.proxy_for;
        let upstream_files = proxy.upstream_artifact_base_url.as_ref().or_else(|| {
            (upstream.as_str().trim_end_matches('/') == consts::DEFAULT_PYPI_INDEX_URL.as_str())
                .then(|| &*PYPI_FILES)
        });

        // Only source prefixes trigger the HTTP middleware.
        let endpoints = [upstream, &proxy.url, &proxy.artifact_base_url];
        for endpoint in endpoints.into_iter().chain(upstream_files) {
            if let Some(mirror) = config
                .mirror_map()
                .keys()
                .find(|url| prefixes_overlap(url, endpoint))
            {
                // Identify both entries without exposing embedded credentials.
                let proxy = proxy
                    .name
                    .as_ref()
                    .map_or_else(|| format!("#{}", position + 1), |name| format!("'{name}'"));

                // Store only the redacted endpoints in the diagnostic.
                return Err(ReqwestClientError::ProxyIndexConflict {
                    mirror: rattler_redaction::strip_url_for_serialization(mirror).to_string(),
                    endpoint: rattler_redaction::strip_url_for_serialization(endpoint).to_string(),
                    proxy,
                });
            }
        }
    }
    Ok(())
}

/// The middlewares pixi adds to the clients uv builds.
///
/// Fails when the authentication store cannot be created, for instance when
/// the configured auth file is malformed, so the problem is reported instead
/// of silently losing credentials.
pub fn uv_middlewares(
    config: &Config,
    client: LazyReqwestClient,
) -> Result<Vec<Arc<dyn Middleware>>, ReqwestClientError> {
    let mut middlewares: Vec<Arc<dyn Middleware>> = Vec::new();

    // Reject every request before any other middleware when in offline mode.
    // uv's own `Connectivity::Offline` already avoids the network, but the
    // middleware guarantees it even for clients uv builds itself.
    if config.offline() {
        middlewares.push(Arc::new(OfflineMiddleware));
    }

    if !config.mirror_map().is_empty() {
        check_proxy_index_mirrors(config)?;
        middlewares.push(Arc::new(mirror_middleware(config)));
        middlewares.push(Arc::new(oci_middleware(client.clone(), config)?));
    }

    // Add authentication middleware after mirror rewriting so it can authenticate
    // against the rewritten URLs (important for mirrors that require different
    // credentials)
    middlewares.push(Arc::new(get_auth_middleware(config)?));
    Ok(middlewares)
}

#[cfg(test)]
mod tests {
    use pixi_config::Config;
    use url::Url;

    use super::*;

    #[test]
    fn test_uv_middlewares_includes_auth_with_mirrors() {
        // Test that authentication middleware is included when mirrors are configured
        // This ensures credentials work with rewritten mirror URLs
        let mut config = Config::default();
        config.mirrors.insert(
            Url::parse("https://pypi.org/simple/").unwrap(),
            vec![Url::parse("https://my-mirror.example.com/simple/").unwrap()],
        );

        let client = LazyReqwestClient::new(&config).unwrap();
        let middlewares = uv_middlewares(&config, client).unwrap();

        // Should have: mirror + OCI + auth middleware
        assert!(
            middlewares.len() >= 3,
            "Expected at least 3 middlewares (mirror, OCI, auth) when mirrors configured, got {}",
            middlewares.len()
        );
    }

    #[test]
    fn test_uv_middlewares_includes_auth_without_mirrors() {
        // Test that authentication middleware is still included even without mirrors
        // This ensures existing non-mirror auth scenarios continue to work
        let config = Config::default();
        let client = LazyReqwestClient::new(&config).unwrap();
        let middlewares = uv_middlewares(&config, client).unwrap();

        // Should have: auth middleware only
        assert_eq!(
            middlewares.len(),
            1,
            "Expected exactly 1 middleware (auth) when no mirrors configured, got {}",
            middlewares.len()
        );
    }

    #[test]
    fn test_uv_middlewares_offline_adds_blocking_middleware() {
        // In offline mode the offline middleware is added even when no mirrors
        // are configured, so uv-built clients cannot reach the network either.
        let config = Config {
            offline: Some(true),
            ..Default::default()
        };
        let client = LazyReqwestClient::new(&config).unwrap();
        let middlewares = uv_middlewares(&config, client).unwrap();

        // Should have: offline + auth middleware
        assert_eq!(
            middlewares.len(),
            2,
            "Expected exactly 2 middlewares (offline, auth) when offline without mirrors, got {}",
            middlewares.len()
        );
    }

    /// A malformed auth file must be reported, not turned into a client
    /// that silently has no credentials.
    #[test]
    fn test_uv_middlewares_reports_a_malformed_auth_file() {
        let dir = tempfile::tempdir().unwrap();
        let auth_file = dir.path().join("auth.json");
        fs_err::write(&auth_file, "not json").unwrap();

        let config = Config {
            authentication_override_file: Some(auth_file),
            ..Default::default()
        };
        let client = LazyReqwestClient::new(&config).unwrap();
        assert!(
            uv_middlewares(&config, client).is_err(),
            "a malformed auth file must be an error"
        );
    }

    // OciMiddleware doesn't expose its auth store, so verify it through Debug output.
    #[test]
    fn test_oci_middleware_uses_the_configured_auth_store() {
        let dir = tempfile::tempdir().unwrap();
        let auth_file = dir.path().join("auth.json");
        fs_err::write(&auth_file, "{}").unwrap();

        let config = Config {
            authentication_override_file: Some(auth_file.clone()),
            ..Default::default()
        };
        let client = LazyReqwestClient::new(&config).unwrap();
        let middleware = oci_middleware(client, &config).unwrap();

        let debug = format!("{middleware:?}");
        assert!(
            debug.contains("auth_storage: Some("),
            "OCI middleware was built without an authentication store: {debug}"
        );
        assert!(
            debug.contains(&format!("{auth_file:?}")),
            "OCI middleware's store does not include the configured auth file: {debug}"
        );
    }
}

/// Behavioral tests for offline mode: with `offline = true`, the full
/// middleware stack produced by [`build_reqwest_middleware_stack`] must reject
/// every request before it reaches the network.
#[cfg(test)]
mod offline_tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use pixi_config::Config;
    use reqwest_middleware::ClientWithMiddleware;

    use super::*;

    /// Spawn a local HTTP server that counts every request it receives.
    async fn spawn_counting_server(hits: Arc<AtomicUsize>) -> String {
        use axum::routing::get;

        let app = axum::Router::new().route(
            "/",
            get(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/")
    }

    fn offline_client() -> ClientWithMiddleware {
        let config = Config {
            offline: Some(true),
            ..Default::default()
        };
        let lazy_client = LazyReqwestClient::new(&config).unwrap();
        let middleware = build_reqwest_middleware_stack(&config, &lazy_client, None).unwrap();
        ClientWithMiddleware::new(lazy_client.into_client(), middleware)
    }

    /// Render an error and its source chain, one cause per line.
    fn error_chain(err: &dyn std::error::Error) -> String {
        let mut lines = vec![err.to_string()];
        let mut source = err.source();
        while let Some(err) = source {
            lines.push(format!("  caused by: {err}"));
            source = err.source();
        }
        lines.join("\n")
    }

    #[tokio::test]
    async fn offline_mode_blocks_requests_before_they_reach_the_network() {
        let hits = Arc::new(AtomicUsize::new(0));
        let url = spawn_counting_server(hits.clone()).await;

        let err = offline_client()
            .get(&url)
            .send()
            .await
            .expect_err("offline mode should reject the request");

        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the server must never see a request in offline mode"
        );
        insta::assert_snapshot!(
            error_chain(&err),
            @"network access is disabled by offline mode"
        );
    }

    #[tokio::test]
    async fn online_mode_does_not_block_requests() {
        // Sanity check: without `offline = true` the same stack lets requests
        // through, so the offline test above really exercises the middleware.
        let hits = Arc::new(AtomicUsize::new(0));
        let url = spawn_counting_server(hits.clone()).await;

        let config = Config::default();
        let lazy_client = LazyReqwestClient::new(&config).unwrap();
        let middleware = build_reqwest_middleware_stack(&config, &lazy_client, None).unwrap();
        let client = ClientWithMiddleware::new(lazy_client.into_client(), middleware);

        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}

/// Behavioral tests for the auth-challenge middleware composed in pixi's
/// production order (Authentication then AuthChallenge).
///
/// These drive a real local HTTP server through a stack mirroring
/// `build_reqwest_middleware_stack`'s tail. A test-only [`StubFlow`] stands in
/// for the production `PrefixAuthAmbientFlow`
#[cfg(test)]
mod challenge_tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use pixi_auth::get_auth_middleware;
    use pixi_config::Config;
    use rattler_networking::{
        AuthChallengeMiddleware, AuthFlow, AuthFlowError, BearerToken, Challenge,
    };
    use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
    use url::Url;

    /// An [`AuthFlow`] that always returns a fixed token and counts how often
    /// it is consulted.
    #[derive(Debug)]
    struct StubFlow {
        token: String,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl AuthFlow for StubFlow {
        async fn acquire_token(
            &self,
            _url: &Url,
            _challenges: &[Challenge],
        ) -> Result<Option<BearerToken>, AuthFlowError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(BearerToken::new(self.token.clone())))
        }
    }

    /// Spawn a server that mimics prefix.dev's private-channel behavior:
    /// answer `403` + `WWW-Authenticate: Bearer` until a request carries the
    /// expected bearer token, then `200`. Counts every request received.
    async fn spawn_challenge_server(accept_token: String, hits: Arc<AtomicUsize>) -> String {
        use axum::{
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
            routing::get,
        };

        let app = axum::Router::new().route(
            "/private/repodata.json",
            get(move |headers: HeaderMap| {
                let hits = hits.clone();
                let expected = format!("Bearer {accept_token}");
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    match headers.get("authorization").and_then(|v| v.to_str().ok()) {
                        Some(auth) if auth == expected => (StatusCode::OK, "ok").into_response(),
                        _ => (
                            // prefix.dev returns 403 (not 401) for anonymous
                            // private reads; the middleware reacts to the
                            // challenge header regardless of status.
                            StatusCode::FORBIDDEN,
                            [("www-authenticate", r#"Bearer realm="prefix.dev""#)],
                            "forbidden",
                        )
                            .into_response(),
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// Build a client whose middleware tail matches production:
    /// Authentication (empty store) followed by AuthChallenge.
    fn client_with_challenge(flow: Arc<StubFlow>) -> ClientWithMiddleware {
        let auth = get_auth_middleware(&Config::default()).unwrap();
        ClientBuilder::new(reqwest::Client::new())
            .with_arc(Arc::new(auth))
            .with_arc(Arc::new(AuthChallengeMiddleware::new(vec![flow])))
            .build()
    }

    #[tokio::test]
    async fn challenge_on_403_triggers_mint_and_replay() {
        let hits = Arc::new(AtomicUsize::new(0));
        let base = spawn_challenge_server("minted-token".to_string(), hits.clone()).await;
        let flow = Arc::new(StubFlow {
            token: "minted-token".to_string(),
            calls: AtomicUsize::new(0),
        });
        let client = client_with_challenge(flow.clone());

        let response = client
            .get(format!("{base}/private/repodata.json"))
            .send()
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            200,
            "403 challenge should be answered and the request replayed with the bearer token"
        );
        assert_eq!(
            flow.calls.load(Ordering::SeqCst),
            1,
            "the auth flow should be consulted exactly once"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "server should see the original challenged request plus one replay"
        );
    }

    #[tokio::test]
    async fn existing_authorization_header_skips_the_challenge_flow() {
        // Stored credentials win: a request that already carries an
        // `Authorization` header is passed straight through and the flow is
        // never consulted (the contract that makes the Auth-before-Challenge
        // ordering safe).
        let hits = Arc::new(AtomicUsize::new(0));
        let base = spawn_challenge_server("minted-token".to_string(), hits.clone()).await;
        let flow = Arc::new(StubFlow {
            token: "should-not-be-used".to_string(),
            calls: AtomicUsize::new(0),
        });
        let client = client_with_challenge(flow.clone());

        let response = client
            .get(format!("{base}/private/repodata.json"))
            .bearer_auth("minted-token")
            .send()
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            200,
            "preset credentials should be accepted"
        );
        assert_eq!(
            flow.calls.load(Ordering::SeqCst),
            0,
            "the challenge flow must not run when Authorization is already present"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "no challenge, so no replay");
    }
}
