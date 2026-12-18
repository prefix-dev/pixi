use std::sync::{Arc, Mutex};

use rattler_networking::authentication_storage::backends::file::FileStorage;
use reqwest::{StatusCode, header::AUTHORIZATION};

use super::*;

/// Records the request that reaches the network instead of sending it.
struct Capture(Arc<Mutex<Vec<Request>>>);

#[async_trait::async_trait]
impl Middleware for Capture {
    async fn handle(
        &self,
        request: Request,
        _extensions: &mut http::Extensions,
        _next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        self.0.lock().expect("not poisoned").push(request);
        Ok(http::Response::builder()
            .status(StatusCode::OK)
            .body("{}")
            .expect("valid response")
            .into())
    }
}

fn storage_with(entries: &[(&str, Authentication)]) -> (tempfile::TempDir, AuthenticationStorage) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("credentials.json");
    let mut storage = AuthenticationStorage::empty();
    storage.add_backend(Arc::new(
        FileStorage::from_path(path).expect("file storage"),
    ));
    for (host, authentication) in entries {
        storage
            .store(host, authentication)
            .expect("store credential");
    }
    (dir, storage)
}

fn shared_login(audience: Option<&str>) -> Authentication {
    Authentication::OAuth {
        audience: audience.map(str::to_string),
        access_token: "fixture-pixi-access-token".into(),
        refresh_token: None,
        expires_at: Some(i64::MAX),
        token_endpoint: "https://prefix.dev/token".into(),
        revocation_endpoint: None,
        client_id: "rattler".into(),
    }
}

/// The `Authorization` header each URL receives through a Basilisk client
/// for `base`. Also checks that requests to production without a login are
/// noticed.
async fn authorization_sent(
    base: &str,
    entries: &[(&str, Authentication)],
    urls: &[&str],
) -> Vec<Option<String>> {
    authorization_sent_with(base, entries, None, urls).await
}

/// Like [`authorization_sent`], with `token` from `PIXI_AUDIT_TOKEN`.
async fn authorization_sent_with(
    base: &str,
    entries: &[(&str, Authentication)],
    token: Option<&str>,
    urls: &[&str],
) -> Vec<Option<String>> {
    let (_dir, storage) = storage_with(entries);
    let token = BasiliskToken::from_env_value(token.map(str::to_string)).expect("valid token");
    let base = Url::parse(base).expect("valid URL");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sent_without_login = Arc::new(AtomicBool::new(false));
    let client = basilisk_middleware(
        ClientBuilder::new(reqwest::Client::new()),
        &base,
        storage,
        token,
        sent_without_login.clone(),
    )
    .with(Capture(captured.clone()))
    .build();
    for url in urls {
        client.post(*url).send().await.expect("captured response");
    }
    let requests = captured.lock().expect("not poisoned");
    assert_eq!(
        sent_without_login.load(Ordering::Relaxed),
        requests.iter().any(|request| {
            production_origin(&base)
                && production_origin(request.url())
                && !request.headers().contains_key(AUTHORIZATION)
        })
    );
    requests
        .iter()
        .map(|request| {
            request
                .headers()
                .get(AUTHORIZATION)
                .map(|value| value.to_str().expect("ascii header").to_string())
        })
        .collect()
}

fn token(value: &str) -> Authentication {
    Authentication::BearerToken(value.to_string())
}

#[tokio::test]
async fn saved_logins_are_sent_to_production_only() {
    for (key, login, expected) in [
        (
            "prefix.dev",
            shared_login(Some(DEFAULT_BASILISK_URL)),
            "Bearer fixture-pixi-access-token",
        ),
        ("*.prefix.dev", token("pfx_fixture"), "Bearer pfx_fixture"),
        ("prefix.dev", token("pfx_fixture"), "Bearer pfx_fixture"),
    ] {
        let entries = [(key, login)];
        let sent = authorization_sent(
            DEFAULT_BASILISK_URL,
            &entries,
            &[
                "https://api.basilisk.prefix.dev/v1/querybatch",
                "https://api.basilisk.prefix.dev:8443/v1/querybatch",
                "http://api.basilisk.prefix.dev/v1/querybatch",
                "https://api.basilisk.prefix.dev.evil.example/v1/querybatch",
                "https://prefix.dev/api",
                "https://api.osv.dev/v1/querybatch",
            ],
        )
        .await;
        assert_eq!(
            sent,
            [Some(expected.to_string()), None, None, None, None, None],
            "{key}"
        );

        // A custom deployment never receives the login.
        let sent = authorization_sent(
            "https://audit.example",
            &entries,
            &["https://audit.example/v1/querybatch"],
        )
        .await;
        assert_eq!(sent, [None], "{key}");
    }
}

#[tokio::test]
async fn the_oauth_login_for_basilisk_is_preferred_over_a_token() {
    for (audience, expected) in [
        (
            Some(DEFAULT_BASILISK_URL),
            "Bearer fixture-pixi-access-token",
        ),
        // Logins for another audience are skipped.
        (None, "Bearer pfx_fixture"),
        (Some("https://prefix.dev"), "Bearer pfx_fixture"),
    ] {
        let sent = authorization_sent(
            DEFAULT_BASILISK_URL,
            &[
                ("prefix.dev", shared_login(audience)),
                ("*.prefix.dev", token("pfx_fixture")),
            ],
            &["https://api.basilisk.prefix.dev/v1/querybatch"],
        )
        .await;
        assert_eq!(sent, [Some(expected.to_string())], "audience {audience:?}");
    }
}

#[tokio::test]
async fn unusable_logins_are_not_sent() {
    for (key, login) in [
        ("prefix.dev", shared_login(None)),
        ("prefix.dev", shared_login(Some("https://prefix.dev"))),
        ("*.prefix.dev", token("")),
        ("*.prefix.dev", token("line\nbreak")),
        (
            "*.prefix.dev",
            Authentication::CondaToken("fixture".to_string()),
        ),
        ("other.example", token("fixture")),
    ] {
        let sent = authorization_sent(
            DEFAULT_BASILISK_URL,
            &[(key, login.clone())],
            &["https://api.basilisk.prefix.dev/v1/querybatch"],
        )
        .await;
        assert_eq!(sent, [None], "{key} {login:?}");
    }
}

fn api_token() -> String {
    format!("bsk_{}", "A1".repeat(20))
}

#[tokio::test]
async fn the_token_is_preferred_and_sent_to_production_only() {
    let login = [("prefix.dev", shared_login(Some(DEFAULT_BASILISK_URL)))];
    let sent = authorization_sent_with(
        DEFAULT_BASILISK_URL,
        &login,
        Some(&api_token()),
        &[
            "https://api.basilisk.prefix.dev/v1/querybatch",
            "https://api.basilisk.prefix.dev:8443/v1/querybatch",
            "http://api.basilisk.prefix.dev/v1/querybatch",
            "https://prefix.dev/api",
            "https://api.osv.dev/v1/querybatch",
        ],
    )
    .await;
    assert_eq!(
        sent,
        [
            Some(format!("Bearer {}", api_token())),
            None,
            None,
            None,
            None
        ]
    );

    // A custom deployment never receives the token.
    let sent = authorization_sent_with(
        "https://audit.example",
        &login,
        Some(&api_token()),
        &["https://audit.example/v1/querybatch"],
    )
    .await;
    assert_eq!(sent, [None]);
}

#[test]
fn only_basilisk_tokens_are_accepted_from_the_environment() {
    let parse = |value: &str| BasiliskToken::from_env_value(Some(value.to_string()));
    for valid in [
        api_token(),
        format!("bsks_{}", "b2".repeat(20)),
        format!(" {} ", api_token()),
    ] {
        assert!(parse(&valid).expect("valid").is_some(), "{valid}");
    }
    for unset in ["", "  "] {
        assert!(parse(unset).expect("unset").is_none());
    }
    assert!(
        BasiliskToken::from_env_value(None)
            .expect("unset")
            .is_none()
    );
    for invalid in [
        "pfx_fixture".to_string(),
        format!("bsk_{}", "A".repeat(39)),
        format!("bsk_{}-", "A".repeat(39)),
        format!("bskx_{}", "A".repeat(40)),
    ] {
        assert!(parse(&invalid).is_err(), "{invalid}");
    }
    let err = parse("pfx_fixture").unwrap_err();
    assert_eq!(
        err.to_string(),
        "`PIXI_AUDIT_TOKEN` is not a Basilisk token, which starts with `bsk_` or `bsks_` followed by 40 letters and digits"
    );
    assert_eq!(
        err.help().map(|help| help.to_string()).as_deref(),
        Some(
            "create a token in the Basilisk settings, or unset `PIXI_AUDIT_TOKEN` to use your prefix.dev login"
        )
    );
    assert!(!format!("{:?}", parse(&api_token()).expect("valid")).contains("A1"));
}

#[test]
fn basilisk_urls_carry_no_credentials_or_query() {
    for url in [
        "https://user:secret@audit.example",
        "https://audit.example/?token=1",
        "https://audit.example/#fragment",
        "ftp://audit.example",
    ] {
        assert!(
            validate_basilisk_url(&Url::parse(url).expect("url")).is_err(),
            "{url}"
        );
    }
    assert!(
        validate_basilisk_url(&Url::parse("https://audit.example/prefix").expect("url")).is_ok()
    );
}
