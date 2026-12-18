//! HTTP clients for the vulnerability databases and threat feeds, built from
//! the effective Pixi configuration.
//!
//! A Basilisk token from `PIXI_AUDIT_TOKEN`, or else the saved `prefix.dev`
//! login, is sent only to the production Basilisk origin. Redirects are never
//! followed, and custom Basilisk deployments, OSV, the threat feeds, and
//! mirrors never see these credentials.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::error::AuditCommandError;
use http_cache_reqwest::{CACacheManager, Cache, CacheMode, HttpCache, HttpCacheOptions};
use pixi_audit::{
    BASILISK_URL_ENV_VAR, BasiliskClient, DEFAULT_BASILISK_URL, DEFAULT_EPSS_BASE_URL,
    DEFAULT_KEV_URL, DEFAULT_OSV_URL, EPSS_BASE_URL_ENV_VAR, EpssClient, KEV_URL_ENV_VAR,
    KevClient, OSV_URL_ENV_VAR, OsvDevClient, TOKEN_ENV_VAR,
};
use pixi_config::{CacheKind, Config};
use rattler_networking::{
    Authentication, AuthenticationMiddleware, AuthenticationStorage, OfflineMiddleware,
};
use reqwest::{
    Request, Response,
    header::{AUTHORIZATION, HeaderValue},
};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware, Middleware, Next};
use reqwest_retry::RetryTransientMiddleware;
use url::{Origin, Url};

/// The credential keys of a `prefix.dev` login, in order of preference. `pixi
/// auth login prefix.dev` saves an OAuth login under the host itself, and a
/// token, given or exchanged in CI, under the wildcard.
const LOGIN_KEYS: [&str; 2] = ["prefix.dev", "*.prefix.dev"];

/// The clients one audit invocation uses.
pub(super) struct AuditClients {
    pub basilisk: BasiliskClient,
    pub osv: OsvDevClient,
    pub epss: EpssClient,
    pub kev: KevClient,
    pub basilisk_url: Url,
    pub osv_url: Url,
    token: bool,
    sent_without_login: Arc<AtomicBool>,
}

/// The credential the production Basilisk instance received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SentCredential {
    /// The token from `PIXI_AUDIT_TOKEN`.
    Token,
    /// The saved `prefix.dev` login.
    Login,
    /// Nothing, because no usable login is saved.
    Nothing,
}

impl AuditClients {
    /// What the production Basilisk instance received. Only meaningful for
    /// a failure that it reported.
    pub fn sent_credential(&self) -> SentCredential {
        if self.token {
            SentCredential::Token
        } else if self.sent_without_login.load(Ordering::Relaxed) {
            SentCredential::Nothing
        } else {
            SentCredential::Login
        }
    }

    pub fn threat_sources(&self) -> pixi_audit::ThreatSources<'_> {
        pixi_audit::ThreatSources {
            epss: Some(&self.epss),
            kev: Some(&self.kev),
        }
    }
}

fn url_from_env(variable: &'static str, default: &str) -> Result<Url, AuditCommandError> {
    let value = std::env::var(variable).unwrap_or_else(|_| default.to_string());
    Url::parse(&value).map_err(|source| AuditCommandError::InvalidUrl {
        variable,
        value,
        source,
    })
}

pub(super) fn build(config: &Config) -> miette::Result<AuditClients> {
    let basilisk_url = url_from_env(BASILISK_URL_ENV_VAR, DEFAULT_BASILISK_URL)?;
    let osv_url = url_from_env(OSV_URL_ENV_VAR, DEFAULT_OSV_URL)?;
    let epss_url = url_from_env(EPSS_BASE_URL_ENV_VAR, DEFAULT_EPSS_BASE_URL)?;
    let kev_url = url_from_env(KEV_URL_ENV_VAR, DEFAULT_KEV_URL)?;
    validate_basilisk_url(&basilisk_url)?;

    let client = || -> miette::Result<reqwest::ClientBuilder> {
        Ok(pixi_utils::reqwest::reqwest_client_builder(Some(config))?
            .danger_accept_invalid_certs(config.tls_no_verify()))
    };
    let general = client()?.build().map_err(AuditCommandError::HttpClient)?;
    let basilisk_http = client()?
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(AuditCommandError::HttpClient)?;

    let storage = pixi_auth::get_auth_store(config).map_err(AuditCommandError::AuthStorage)?;
    let token = BasiliskToken::from_env_value(std::env::var(TOKEN_ENV_VAR).ok())?;
    if token.is_some() && !production_origin(&basilisk_url) {
        tracing::warn!(
            "{TOKEN_ENV_VAR} is only sent to {DEFAULT_BASILISK_URL}, so the audit does not use it for {basilisk_url}"
        );
    }
    let token = token.filter(|_| production_origin(&basilisk_url));

    let offline = config.offline();
    let sent_without_login = Arc::new(AtomicBool::new(false));
    let uses_token = token.is_some();
    let basilisk = basilisk_middleware(
        base_stack(basilisk_http, offline),
        &basilisk_url,
        storage,
        token,
        sent_without_login.clone(),
    )
    .build();
    let osv = base_stack(general.clone(), offline).build();
    let threat = threat_feed_client(
        base_stack(general, offline).build(),
        config.cache_dir_for(CacheKind::Audit)?.join("http-cache"),
        offline,
    );

    Ok(AuditClients {
        basilisk: BasiliskClient::new(basilisk, basilisk_url.clone()),
        osv: OsvDevClient::new(osv, osv_url.clone()),
        epss: EpssClient::new(threat.clone(), epss_url),
        kev: KevClient::new(threat, kev_url),
        basilisk_url,
        osv_url,
        token: uses_token,
        sent_without_login,
    })
}

/// Offline rejection first, so no request reaches the network, then retries.
fn base_stack(client: reqwest::Client, offline: bool) -> ClientBuilder {
    let mut builder = ClientBuilder::new(client);
    if offline {
        builder = builder.with(OfflineMiddleware);
    }
    builder.with(RetryTransientMiddleware::new_with_policy(
        pixi_utils::reqwest::default_retry_policy(),
    ))
}

/// Threat-feed responses are cached, so the KEV catalog is revalidated rather
/// than downloaded on every run. The cache sits in front of the caller's
/// stack: offline, a cached response is served regardless of freshness and
/// only a miss reaches the offline rejection. Cached feeds only enrich
/// rankings; they are not an offline vulnerability database.
fn threat_feed_client(
    stack: ClientWithMiddleware,
    cache_dir: PathBuf,
    offline: bool,
) -> ClientWithMiddleware {
    ClientBuilder::new(reqwest::Client::new())
        .with(Cache(HttpCache {
            mode: if offline {
                CacheMode::ForceCache
            } else {
                CacheMode::Default
            },
            manager: CACacheManager {
                path: cache_dir,
                remove_opts: Default::default(),
            },
            options: HttpCacheOptions::default(),
        }))
        .with(DelegateToClient(stack))
        .build()
}

/// Terminal middleware handing the request to another client's stack.
struct DelegateToClient(ClientWithMiddleware);

#[async_trait::async_trait]
impl Middleware for DelegateToClient {
    async fn handle(
        &self,
        request: Request,
        extensions: &mut http::Extensions,
        _next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        self.0.execute_with_extensions(request, extensions).await
    }
}

fn validate_basilisk_url(url: &Url) -> miette::Result<()> {
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        miette::bail!(
            "{BASILISK_URL_ENV_VAR} must be an HTTP(S) URL without credentials, query parameters, or a fragment"
        );
    }
    Ok(())
}

/// A Basilisk API (`bsk_`) or service (`bsks_`) token, redacted in debug
/// output.
#[derive(Clone)]
pub(super) struct BasiliskToken(String);

impl BasiliskToken {
    const PREFIXES: [&str; 2] = ["bsk_", "bsks_"];
    /// The length of a token without its prefix.
    const BODY_LENGTH: usize = 40;

    /// Reads the value of `PIXI_AUDIT_TOKEN`. An empty value counts as unset.
    pub(super) fn from_env_value(value: Option<String>) -> miette::Result<Option<Self>> {
        let Some(value) = value.map(|value| value.trim().to_owned()) else {
            return Ok(None);
        };
        if value.is_empty() {
            return Ok(None);
        }
        let valid = Self::PREFIXES.iter().any(|prefix| {
            value.strip_prefix(prefix).is_some_and(|body| {
                body.len() == Self::BODY_LENGTH && body.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        });
        if !valid {
            miette::bail!(
                help = format!(
                    "create a token in the Basilisk settings, or unset `{TOKEN_ENV_VAR}` to use your prefix.dev login"
                ),
                "`{TOKEN_ENV_VAR}` is not a Basilisk token, which starts with `bsk_` or `bsks_` followed by 40 letters and digits"
            );
        }
        Ok(Some(Self(value)))
    }
}

impl std::fmt::Debug for BasiliskToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BasiliskToken(<redacted>)")
    }
}

/// Whether `url` belongs to the production Basilisk instance, the only one
/// that receives credentials.
pub(super) fn production_origin(url: &Url) -> bool {
    url.origin()
        == Url::parse(DEFAULT_BASILISK_URL)
            .expect("the default Basilisk URL is valid")
            .origin()
}

/// Adds `token`, or else the saved `prefix.dev` login, to `builder` if
/// `base_url` is the production instance, without ever initiating a login.
/// Sets `sent_without_login` when a request to it goes out without either.
pub(super) fn basilisk_middleware(
    builder: ClientBuilder,
    base_url: &Url,
    storage: AuthenticationStorage,
    token: Option<BasiliskToken>,
    sent_without_login: Arc<AtomicBool>,
) -> ClientBuilder {
    if !production_origin(base_url) {
        return builder;
    }
    let origin = base_url.origin();
    match token {
        Some(token) => builder.with(TokenMiddleware { token, origin }),
        None => builder.with(SharedLogin {
            storage,
            origin,
            warned: AtomicBool::new(false),
            sent_without_login,
        }),
    }
}

/// Sends the token from `PIXI_AUDIT_TOKEN` to the production Basilisk origin.
struct TokenMiddleware {
    token: BasiliskToken,
    origin: Origin,
}

#[async_trait::async_trait]
impl Middleware for TokenMiddleware {
    async fn handle(
        &self,
        mut request: Request,
        extensions: &mut http::Extensions,
        next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        if request.url().origin() == self.origin {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", self.token.0))
                .map_err(reqwest_middleware::Error::middleware)?;
            value.set_sensitive(true);
            request.headers_mut().insert(AUTHORIZATION, value);
        }
        next.run(request, extensions).await
    }
}

/// Borrows the saved `prefix.dev` login for the production Basilisk origin.
struct SharedLogin {
    storage: AuthenticationStorage,
    origin: Origin,
    warned: AtomicBool,
    sent_without_login: Arc<AtomicBool>,
}

impl SharedLogin {
    /// The key of the saved login to send. An OAuth login names its audience,
    /// so one for another service is not sent. Other tokens do not, and
    /// Basilisk decides whether it accepts them.
    fn key(&self) -> Option<&'static str> {
        let mut problem = None;
        for key in LOGIN_KEYS {
            let usable = match self.storage.get(key) {
                Ok(Some(Authentication::OAuth {
                    audience,
                    access_token,
                    ..
                })) => {
                    audience.as_deref() == Some(DEFAULT_BASILISK_URL) && is_bearer(&access_token)
                }
                Ok(Some(Authentication::BearerToken(token))) => is_bearer(&token),
                Ok(_) => continue,
                Err(_) => {
                    problem.get_or_insert("could not read the saved prefix.dev login");
                    continue;
                }
            };
            if usable {
                return Some(key);
            }
            problem.get_or_insert("the saved prefix.dev login is not valid for Basilisk");
        }
        if let Some(problem) = problem
            && !self.warned.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                "{problem}, so the audit does not use it. Run `pixi auth login prefix.dev` to log in again"
            );
        }
        None
    }
}

/// Whether `token` can be sent as a bearer token.
fn is_bearer(token: &str) -> bool {
    !token.is_empty() && HeaderValue::from_str(&format!("Bearer {token}")).is_ok()
}

#[async_trait::async_trait]
impl Middleware for SharedLogin {
    async fn handle(
        &self,
        request: Request,
        extensions: &mut http::Extensions,
        next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        if request.url().origin() != self.origin {
            return next.run(request, extensions).await;
        }
        let Some(key) = self.key() else {
            self.sent_without_login.store(true, Ordering::Relaxed);
            return next.run(request, extensions).await;
        };
        AuthenticationMiddleware::from_auth_storage(self.storage.clone())
            .with_credentials_from(url::Host::Domain(key.to_owned()), [self.origin.clone()])
            .handle(request, extensions, next)
            .await
    }
}

#[cfg(test)]
mod tests;
