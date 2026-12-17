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

    #[error(transparent)]
    Audit(LockFileAuditError),
}

// Lets a boxed error be the `#[diagnostic_source]` of another.
impl std::borrow::Borrow<dyn miette::Diagnostic> for Box<AuditCommandError> {
    fn borrow(&self) -> &(dyn miette::Diagnostic + 'static) {
        self.as_ref()
    }
}

impl From<LockFileAuditError> for AuditCommandError {
    fn from(error: LockFileAuditError) -> Self {
        match &error {
            // Only the production instance receives the prefix.dev login, so
            // logging in does not help with any other.
            LockFileAuditError::Audit(AuditError::Status { url, status, .. })
                if *status == reqwest::StatusCode::UNAUTHORIZED && production_origin(url) =>
            {
                Self::Unauthorized(error)
            }
            _ => Self::Audit(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_error(url: &str, status: reqwest::StatusCode) -> miette::Report {
        miette::Report::new(AuditCommandError::from(LockFileAuditError::Audit(
            AuditError::Status {
                url: url.parse().expect("valid URL"),
                status,
                message: Some("unauthorized".to_string()),
            },
        )))
    }

    #[test]
    fn a_rejected_basilisk_request_suggests_to_log_in() {
        let report = status_error(
            "https://api.basilisk.prefix.dev/v1/querybatch",
            reqwest::StatusCode::UNAUTHORIZED,
        );
        insta::assert_snapshot!(
            pixi_test_utils::format_diagnostic(report.as_ref()),
            @"
        × not authorized to query the vulnerability database
        ╰─▶ the vulnerability database at https://api.basilisk.prefix.dev/v1/querybatch returned HTTP 401 Unauthorized: unauthorized
        help: run `pixi auth login prefix.dev` to log in
        "
        );
    }

    #[test]
    fn logging_in_is_not_suggested_where_it_does_not_help() {
        for (url, status) in [
            (
                "https://audit.example/v1/querybatch",
                reqwest::StatusCode::UNAUTHORIZED,
            ),
            (
                "https://api.osv.dev/v1/querybatch",
                reqwest::StatusCode::UNAUTHORIZED,
            ),
            (
                "https://api.basilisk.prefix.dev/v1/querybatch",
                reqwest::StatusCode::FORBIDDEN,
            ),
        ] {
            assert!(status_error(url, status).help().is_none(), "{url} {status}");
        }
    }
}
