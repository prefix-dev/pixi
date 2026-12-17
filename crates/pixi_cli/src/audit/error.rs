//! Errors of `pixi audit` that are not reported by the engine or Pixi core.

use std::path::PathBuf;

use pixi_audit::{AuditError, LockFileAuditError};

use super::clients::production_origin;

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(super) enum AuditCommandError {
    #[error("failed to check audit inputs for changes")]
    CheckInputs(#[source] std::io::Error),

    #[error("failed to read the review response")]
    Prompt(#[source] dialoguer::Error),

    #[error("failed to render the manifest")]
    RenderManifest(#[source] pixi_manifest::ManifestRenderError),

    #[error("cannot preview non-UTF-8 manifest '{}'", .0.display())]
    ManifestEncoding(PathBuf, #[source] std::str::Utf8Error),

    #[error("failed to print the lock file changes")]
    PrintDiff(#[source] std::io::Error),

    #[error("invalid {variable} value '{value}'")]
    InvalidUrl {
        variable: &'static str,
        value: String,
        #[source]
        source: url::ParseError,
    },

    #[error("failed to construct the HTTP client")]
    HttpClient(#[source] reqwest::Error),

    #[error("failed to load the authentication storage")]
    AuthStorage(#[source] rattler_networking::AuthenticationStorageError),

    #[error("failed to read '{}'", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to save '{}'", .0.display())]
    SaveManifest(PathBuf, #[source] std::io::Error),

    #[error("not authorized to query the vulnerability database")]
    #[diagnostic(help("run `pixi auth login prefix.dev` to log in"))]
    Unauthorized(#[source] LockFileAuditError),

    /// Failed for another reason, but would need a login to succeed.
    #[error("failed to query the vulnerability database without a prefix.dev login")]
    #[diagnostic(help(
        "run `pixi auth login prefix.dev` to log in. If that does not help, the service may be unavailable: try again later"
    ))]
    MissingLogin(#[source] LockFileAuditError),

    #[error(transparent)]
    Audit(LockFileAuditError),
}

// Lets a boxed error be the `#[diagnostic_source]` of another.
impl std::borrow::Borrow<dyn miette::Diagnostic> for Box<AuditCommandError> {
    fn borrow(&self) -> &(dyn miette::Diagnostic + 'static) {
        self.as_ref()
    }
}

impl AuditCommandError {
    /// Classifies a failed audit. `sent_without_login` is whether the
    /// production instance was queried without a login.
    pub fn from_audit(error: LockFileAuditError, sent_without_login: bool) -> Self {
        match &error {
            // Only the production instance receives the prefix.dev login, so
            // logging in does not help with any other.
            LockFileAuditError::Audit(AuditError::Status { url, status, .. })
                if production_origin(url) =>
            {
                if *status == reqwest::StatusCode::UNAUTHORIZED {
                    Self::Unauthorized(error)
                } else if sent_without_login {
                    Self::MissingLogin(error)
                } else {
                    Self::Audit(error)
                }
            }
            _ => Self::Audit(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASILISK: &str = "https://api.basilisk.prefix.dev/v1/querybatch";

    fn status_error(
        url: &str,
        status: reqwest::StatusCode,
        sent_without_login: bool,
    ) -> miette::Report {
        miette::Report::new(AuditCommandError::from_audit(
            LockFileAuditError::Audit(AuditError::Status {
                url: url.parse().expect("valid URL"),
                status,
                message: None,
            }),
            sent_without_login,
        ))
    }

    #[test]
    fn a_rejected_basilisk_request_suggests_to_log_in() {
        let report = status_error(BASILISK, reqwest::StatusCode::UNAUTHORIZED, false);
        insta::assert_snapshot!(
            pixi_test_utils::format_diagnostic(report.as_ref()),
            @"
        × not authorized to query the vulnerability database
        ╰─▶ the vulnerability database at https://api.basilisk.prefix.dev/v1/querybatch returned HTTP 401 Unauthorized
        help: run `pixi auth login prefix.dev` to log in
        "
        );
    }

    #[test]
    fn a_failed_basilisk_request_without_a_login_suggests_to_log_in() {
        let report = status_error(BASILISK, reqwest::StatusCode::SERVICE_UNAVAILABLE, true);
        insta::assert_snapshot!(
            pixi_test_utils::format_diagnostic(report.as_ref()),
            @"
        × failed to query the vulnerability database without a prefix.dev login
        ╰─▶ the vulnerability database at https://api.basilisk.prefix.dev/v1/querybatch returned HTTP 503 Service Unavailable
        help: run `pixi auth login prefix.dev` to log in. If that does not help, the service may be unavailable: try again later
        "
        );
    }

    #[test]
    fn logging_in_is_not_suggested_where_it_does_not_help() {
        for (url, status, sent_without_login) in [
            (
                "https://audit.example/v1/querybatch",
                reqwest::StatusCode::UNAUTHORIZED,
                false,
            ),
            (
                "https://api.osv.dev/v1/querybatch",
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                true,
            ),
            // A login was sent, so the failure has another cause.
            (BASILISK, reqwest::StatusCode::FORBIDDEN, false),
            (BASILISK, reqwest::StatusCode::SERVICE_UNAVAILABLE, false),
        ] {
            assert!(
                status_error(url, status, sent_without_login)
                    .help()
                    .is_none(),
                "{url} {status}"
            );
        }
    }
}
